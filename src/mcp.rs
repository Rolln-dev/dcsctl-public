//! `mcp` is the `dcsctl-mcp` front end: a stdio MCP server built on `rmcp` with
//! a hand-written handler that answers `initialize`, `tools/list` and
//! `tools/call`.
//!
//! Execution context: a process an MCP client launches, speaking line-delimited
//! JSON-RPC on standard input and standard output, for as long as the client
//! keeps the pipe open. Startup reads `config.toml` (the `-c` option or
//! `DCSCTL_CONFIG`) and contacts nothing. Side effects arrive only with a tool
//! call: hook requests, DCS process launches, edits under a profile writedir,
//! and PNG writes. Standard output carries protocol messages only; the help
//! text goes to standard output at startup, and every startup error and
//! transport diagnostic goes to standard error.
//!
//! The tool surface is data, not generated code: `src/mcp_tools.json` holds the
//! 36 tool definitions in full (first taken from the old Python server, which
//! this build is no longer held to). Each call is validated against the stored
//! `inputSchema` with pydantic-style lax acceptance rules before any profile
//! lookup.
//!
//! `tools/list` advertises a compact form of the stored tools, built once at
//! server construction by `compact_tool`: no `outputSchema`, no `title`
//! keywords inside `inputSchema`, `X | None` properties folded into `X`, and
//! descriptions on one line. Calls keep validating against the full stored
//! schemas and keep returning `structuredContent`, so what a call accepts and
//! returns is unchanged.

use std::io::Write;
use std::sync::{Arc, Mutex, PoisonError};

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData as McpError, ServerHandler, ServiceExt};
use serde_json::{json, Map, Value};

use crate::config::Config;
use crate::control::{CameraArgs, DcsControl};
use crate::pyfmt;
use crate::scenario;
use crate::trial;

/// The 36 tools in full: name, description, `inputSchema`, `outputSchema`
/// and annotations. `tools/list` serves them through [`compact_tool`].
const TOOLS_JSON: &str = include_str!("mcp_tools.json");

/// The `instructions` text Python's server sends in its `initialize` result.
const INSTRUCTIONS: &str = "Control DCS World on this Windows host. Use dcs_profiles to choose a profile; omitted profiles use config.toml's default. Client mission loads try DCS.startMission in the running client, then restart with --mission if that fails; pass restart to force the relaunch. Offline server mission loads/runs/next may edit settings and start or restart the server. Lifecycle results report process launch/exit, not mission loading completion; check dcs_status.";

/// Python's `dcsctl-mcp --help`, written with `\r\n` line ends by [`Crlf`].
const HELP: &str = "usage: dcsctl-mcp [-h] [-c CONFIG]\n\nExpose dcsctl as a local stdio MCP server.\n\noptions:\n  -h, --help            show this help message and exit\n  -c CONFIG, --config CONFIG\n                        config.toml path (or DCSCTL_CONFIG)\n";

/// The usage line Python prints at the head of the help text and before every
/// usage error.
const USAGE: &str = "usage: dcsctl-mcp [-h] [-c CONFIG]\n";

/// The program name Python's parser prints in its usage and error lines.
const PROG: &str = "dcsctl-mcp";

/// The `title` suffix of the pydantic model each tool's arguments are validated
/// against, so the validation error names `<tool>Arguments`.
const ARGUMENTS_SUFFIX: &str = "Arguments";

/// Serialize one tool result as the Python SDK serializes it into the result's
/// single text content block: `pydantic_core.to_json(result, indent=2)`, which
/// keeps non-ASCII characters literal (unlike [`pyfmt::dumps`]), escapes only
/// what JSON requires, and lays out two spaces per nesting level with one item
/// per line.
fn dumps_text(value: &Value) -> String {
    let mut out = String::new();
    write_text_value(value, 0, &mut out);
    out
}

/// Write `value` at nesting level `depth` in the `indent=2` layout; scalars and
/// empty containers are written inline, as Python does.
fn write_text_value(value: &Value, depth: usize, out: &mut String) {
    let newline = |out: &mut String, depth: usize| {
        out.push('\n');
        for _ in 0..depth {
            out.push_str("  ");
        }
    };
    match value {
        Value::Array(items) if !items.is_empty() => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                newline(out, depth + 1);
                write_text_value(item, depth + 1, out);
            }
            newline(out, depth);
            out.push(']');
        }
        Value::Object(map) if !map.is_empty() => {
            out.push('{');
            for (index, (key, item)) in map.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                newline(out, depth + 1);
                write_text_str(key, out);
                out.push_str(": ");
                write_text_value(item, depth + 1, out);
            }
            newline(out, depth);
            out.push('}');
        }
        Value::String(text) => write_text_str(text, out),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                out.push_str(&integer.to_string());
            } else if let Some(unsigned) = number.as_u64() {
                out.push_str(&unsigned.to_string());
            } else if let Some(float) = number.as_f64() {
                out.push_str(&pyfmt::py_float(float));
            }
        }
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Null => out.push_str("null"),
        Value::Array(_) | Value::Object(_) => {
            out.push_str(if value.is_array() { "[]" } else { "{}" })
        }
    }
}

/// Write one JSON string with `ensure_ascii=False`: the escapes JSON requires,
/// non-ASCII characters literal.
fn write_text_str(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Python's `repr` of a JSON value, as pydantic prints it in a validation
/// error's `input_value=`.
fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => pyfmt::repr_str(text),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(py_repr).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(key, item)| format!("{}: {}", pyfmt::repr_str(key), py_repr(item)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// The Python type name of a JSON value, as pydantic prints it in a validation
/// error's `input_type=`.
fn py_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(number) => {
            if number.is_i64() || number.is_u64() {
                "int"
            } else {
                "float"
            }
        }
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Python's text-mode stream on Windows: every `\n` becomes `\r\n`, which is
/// how Python writes its help, usage and error lines.
struct Crlf<'a>(&'a mut dyn Write);

impl Write for Crlf<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut translated = Vec::with_capacity(buf.len());
        for &byte in buf {
            if byte == b'\n' {
                translated.push(b'\r');
            }
            translated.push(byte);
        }
        self.0.write_all(&translated)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

/// One argument's declared type, read from a tool's stored `inputSchema`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    /// `int`: JSON integers, integral floats, booleans, and strings pydantic's
    /// lax mode accepts.
    Int,
    /// `float`: JSON numbers, booleans, and numeric strings (including `inf`).
    Float,
    /// `bool`: booleans, `0`/`1`, and the accepted words.
    Bool,
    /// `str`: strings only.
    Str,
    /// `int | str` (`dcs_force_slot.player`): a JSON string stays a string.
    IntOrStr,
    /// `dict[str, float]`.
    MapStrFloat,
    /// `dict[str, str]`.
    MapStrStr,
    /// `dict[str, Any]`.
    MapAny,
    /// `list[dict[str, Any]]`.
    ListOfObjects,
    /// Anything, unvalidated.
    Any,
}

/// One argument of one tool: its name, declared [`Kind`], whether the schema
/// allows `null`, whether the tool requires it, and the default Python's
/// argument model supplies when a call omits it.
struct Arg {
    name: String,
    kind: Kind,
    nullable: bool,
    required: bool,
    default: Option<Value>,
}

/// One pydantic-style validation failure: the field path (`index`,
/// `position.x`, `steps.0`) and the message line printed under it.
struct FieldError {
    field: String,
    message: String,
}

/// The argument model of one tool, in the schema's property order: pydantic
/// builds its model from the signature, so its field order, its defaults and its
/// error order all follow `inputSchema`.
fn model_for(tool: &Tool) -> Vec<Arg> {
    let schema = &tool.input_schema;
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };
    properties
        .iter()
        .filter_map(|(name, property)| {
            let (kind, nullable) = kind_of(property)?;
            Some(Arg {
                name: name.clone(),
                kind,
                nullable,
                required: required.iter().any(|field| *field == name),
                default: property.get("default").cloned(),
            })
        })
        .collect()
}

/// The [`Kind`] of one schema property and whether it accepts `null`, read from
/// the shapes `mcp_tools.json` contains: a plain `type`, an object with
/// `additionalProperties`, an array of objects, and `anyOf` with a `null` branch
/// (`X | None`) or the `int | str` union.
fn kind_of(schema: &Value) -> Option<(Kind, bool)> {
    if let Some(branches) = schema.get("anyOf").and_then(Value::as_array) {
        let base: Vec<&Value> = branches
            .iter()
            .filter(|branch| branch.get("type").and_then(Value::as_str) != Some("null"))
            .collect();
        let nullable = base.len() != branches.len();
        let kind = match base.as_slice() {
            [one] => kind_of(one)?.0,
            [a, b] => {
                let first = a.get("type").and_then(Value::as_str)?;
                let second = b.get("type").and_then(Value::as_str)?;
                if first == "integer" && second == "string" {
                    Kind::IntOrStr
                } else {
                    return None;
                }
            }
            _ => return None,
        };
        return Some((kind, nullable));
    }
    let kind = match schema.get("type").and_then(Value::as_str) {
        Some("integer") => Kind::Int,
        Some("number") => Kind::Float,
        Some("boolean") => Kind::Bool,
        Some("string") => Kind::Str,
        Some("array") => Kind::ListOfObjects,
        Some("object") => {
            let inner = schema
                .get("additionalProperties")
                .and_then(Value::as_object)
                .and_then(|spec| spec.get("type"))
                .and_then(Value::as_str);
            match inner {
                Some("number") => Kind::MapStrFloat,
                Some("string") => Kind::MapStrStr,
                _ => Kind::MapAny,
            }
        }
        _ => return None,
    };
    Some((kind, false))
}

/// Validate a call's arguments as pydantic's lax mode does, in the model's field
/// order: a declared argument that is absent takes its default, is a "Missing
/// required argument" failure when it has none, and is coerced when present;
/// names the tool does not declare are ignored. The map returned on success is
/// complete (defaults filled in), which is what reaches `control`.
fn validate(
    model: &[Arg],
    given: &Map<String, Value>,
) -> Result<Map<String, Value>, Vec<FieldError>> {
    let mut prepared = Map::new();
    let mut errors: Vec<FieldError> = Vec::new();
    for arg in model {
        match given.get(&arg.name) {
            None => {
                if let Some(default) = &arg.default {
                    prepared.insert(arg.name.clone(), default.clone());
                } else if arg.required {
                    errors.push(FieldError {
                        field: arg.name.clone(),
                        message: "Missing required argument".to_owned(),
                    });
                }
            }
            Some(value) => {
                if value.is_null() && arg.nullable {
                    prepared.insert(arg.name.clone(), Value::Null);
                    continue;
                }
                if let Some(coerced) = coerce(arg.kind, &arg.name, value, &mut errors) {
                    prepared.insert(arg.name.clone(), coerced);
                }
            }
        }
    }
    if errors.is_empty() {
        Ok(prepared)
    } else {
        Err(errors)
    }
}

/// Coerce one value to `kind`, pushing one [`FieldError`] per refused branch, and
/// return the value that reaches `control`.
fn coerce(kind: Kind, path: &str, value: &Value, errors: &mut Vec<FieldError>) -> Option<Value> {
    match kind {
        Kind::Int => coerce_int(path, value, errors),
        Kind::Float => coerce_float(path, value, errors),
        Kind::Bool => coerce_bool(path, value, errors),
        Kind::Str => {
            if value.is_string() {
                Some(value.clone())
            } else {
                refuse(path, "string", "string_type", None, value, errors)
            }
        }
        Kind::IntOrStr => {
            if value.is_string() {
                return Some(value.clone());
            }
            // pydantic reports every union branch, the `int` one first, and
            // names each field `<field>.<branch>`.
            let coerced = coerce_int(&format!("{path}.int"), value, errors);
            if coerced.is_none() {
                errors.push(FieldError {
                    field: format!("{path}.str"),
                    message: message("string", "string_type", value),
                });
            }
            coerced
        }
        Kind::MapStrFloat | Kind::MapStrStr | Kind::MapAny => coerce_map(kind, path, value, errors),
        Kind::ListOfObjects => coerce_list(path, value, errors),
        Kind::Any => Some(value.clone()),
    }
}

/// Coerce to `int`, saturating past `i64` as `scenario`'s mission index does.
fn coerce_int(path: &str, value: &Value, errors: &mut Vec<FieldError>) -> Option<Value> {
    let integer = match value {
        Value::Bool(on) => i64::from(*on),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                integer
            } else if let Some(unsigned) = number.as_u64() {
                clamp_i128(i128::from(unsigned))
            } else if let Some(float) = number.as_f64() {
                if float == float.trunc() {
                    clamp_f64(float)
                } else {
                    return refuse(
                        path,
                        "integer",
                        "int_from_float",
                        Some("got a number with a fractional part"),
                        value,
                        errors,
                    );
                }
            } else {
                return refuse(path, "integer", "int_type", None, value, errors);
            }
        }
        Value::String(text) => match pyd_int(text) {
            Some(integer) => integer,
            None => {
                return refuse(
                    path,
                    "integer",
                    "int_parsing",
                    Some("unable to parse string as an integer"),
                    value,
                    errors,
                );
            }
        },
        _ => return refuse(path, "integer", "int_type", None, value, errors),
    };
    Some(json!(integer))
}

/// Coerce to `float`, accepting the numeric strings Python's `float()` accepts.
fn coerce_float(path: &str, value: &Value, errors: &mut Vec<FieldError>) -> Option<Value> {
    let float = match value {
        Value::Bool(on) => {
            if *on {
                1.0
            } else {
                0.0
            }
        }
        Value::Number(number) => number.as_f64().unwrap_or(f64::NAN),
        Value::String(text) => match pyd_float(text) {
            Some(float) => float,
            None => {
                return refuse(
                    path,
                    "number",
                    "float_parsing",
                    Some("unable to parse string as a number"),
                    value,
                    errors,
                );
            }
        },
        _ => return refuse(path, "number", "float_type", None, value, errors),
    };
    Some(float_value(float))
}

/// Coerce to `bool`: `0`/`1`, the accepted words, and nothing else.
fn coerce_bool(path: &str, value: &Value, errors: &mut Vec<FieldError>) -> Option<Value> {
    let flag = match value {
        Value::Bool(on) => *on,
        Value::Number(number) => bool_from_number(path, number, value, errors)?,
        Value::String(text) => match pyd_bool(text) {
            Some(flag) => flag,
            None => {
                return refuse(
                    path,
                    "boolean",
                    "bool_parsing",
                    Some("unable to interpret input"),
                    value,
                    errors,
                );
            }
        },
        _ => return refuse(path, "boolean", "bool_type", None, value, errors),
    };
    Some(json!(flag))
}

/// The `bool` a JSON number stands for: `0` and `1` pass, other integers and
/// integral floats are "unable to interpret", and a fractional float is a type
/// failure (all three measured on pydantic).
fn bool_from_number(
    path: &str,
    number: &serde_json::Number,
    value: &Value,
    errors: &mut Vec<FieldError>,
) -> Option<bool> {
    if let Some(integer) = number.as_i64() {
        return match integer {
            0 => Some(false),
            1 => Some(true),
            _ => refuse(
                path,
                "boolean",
                "bool_parsing",
                Some("unable to interpret input"),
                value,
                errors,
            ),
        };
    }
    match number.as_f64() {
        Some(float) if float == float.trunc() => match float {
            0.0 => Some(false),
            1.0 => Some(true),
            _ => refuse(
                path,
                "boolean",
                "bool_parsing",
                Some("unable to interpret input"),
                value,
                errors,
            ),
        },
        // pydantic reads a fractional float as not a boolean at all.
        Some(_) | None => refuse(path, "boolean", "bool_type", None, value, errors),
    }
}

/// Coerce a `dict[str, X]`: an object whose every value coerces to `X`, with one
/// error per refused value at `<field>.<key>`.
fn coerce_map(
    kind: Kind,
    path: &str,
    value: &Value,
    errors: &mut Vec<FieldError>,
) -> Option<Value> {
    let Value::Object(map) = value else {
        return refuse(path, "dictionary", "dict_type", None, value, errors);
    };
    let item = match kind {
        Kind::MapStrFloat => Kind::Float,
        Kind::MapStrStr => Kind::Str,
        _ => Kind::Any,
    };
    let mut prepared = Map::new();
    let before = errors.len();
    for (key, inner) in map {
        if let Some(coerced) = coerce(item, &format!("{path}.{key}"), inner, errors) {
            prepared.insert(key.clone(), coerced);
        }
    }
    if errors.len() > before {
        None
    } else {
        Some(Value::Object(prepared))
    }
}

/// Coerce a `list[dict[str, Any]]`: an array of objects, with one error per
/// refused item at `<field>.<index>`.
fn coerce_list(path: &str, value: &Value, errors: &mut Vec<FieldError>) -> Option<Value> {
    let Value::Array(items) = value else {
        return refuse(path, "list", "list_type", None, value, errors);
    };
    let mut prepared = Vec::new();
    let before = errors.len();
    for (index, item) in items.iter().enumerate() {
        if item.is_object() {
            prepared.push(item.clone());
        } else {
            errors.push(FieldError {
                field: format!("{path}.{index}"),
                message: message("dictionary", "dict_type", item),
            });
        }
    }
    if errors.len() > before {
        None
    } else {
        Some(Value::Array(prepared))
    }
}

/// The value a coerced `float` is kept as: a JSON number, or, for `inf` and
/// `nan` (which JSON cannot carry), the text Python prints for it, read back by
/// [`float_arg`].
fn float_value(float: f64) -> Value {
    serde_json::Number::from_f64(float)
        .map(Value::Number)
        .unwrap_or_else(|| json!(pyfmt::py_float(float)))
}

/// A [`Value`] coerced to `float`, as `control` takes it.
fn float_arg(args: &Map<String, Value>, key: &str) -> f64 {
    match args.get(key) {
        Some(Value::String(text)) => pyd_float(text).unwrap_or(f64::NAN),
        Some(value) => value.as_f64().unwrap_or(f64::NAN),
        None => 0.0,
    }
}

/// Record one pydantic-style failure for `path` and return `None`, so a
/// coercion can refuse a value while returning its own type.
fn refuse<T>(
    path: &str,
    what: &str,
    tag: &str,
    detail: Option<&str>,
    value: &Value,
    errors: &mut Vec<FieldError>,
) -> Option<T> {
    let text = match detail {
        Some(detail) => parse_message(what, tag, detail, value),
        None => message(what, tag, value),
    };
    errors.push(FieldError {
        field: path.to_owned(),
        message: text,
    });
    None
}

/// One pydantic-style message line: what was expected, the failure type tag, and
/// the input value with its Python type. Rust's message text may differ from
/// pydantic's; the count line, the field names and their order are stable.
fn message(what: &str, tag: &str, value: &Value) -> String {
    format!(
        "Input should be a valid {what} [type={tag}, input_value={}, input_type={}]",
        py_repr(value),
        py_type(value)
    )
}

/// The message form for a value of the right shape that does not parse.
fn parse_message(what: &str, tag: &str, detail: &str, value: &Value) -> String {
    format!(
        "Input should be a valid {what}, {detail} [type={tag}, input_value={}, input_type={}]",
        py_repr(value),
        py_type(value)
    )
}

/// pydantic's lax `int` from a string: surrounding whitespace, a sign,
/// underscores between digits, and an all-zero fraction, so `" 3 "`, `"+7"`,
/// `"2_0"` and `"2.0"` pass while `"2.5"`, `"1e3"`, `"2."` and `"1__0"` do not.
/// Past `i128` there is no value to keep, so it saturates as `scenario`'s
/// mission index does.
fn pyd_int(text: &str) -> Option<i64> {
    let body = text.trim_matches(|c: char| c.is_ascii_whitespace());
    let (negative, rest) = match body.strip_prefix('-') {
        Some(tail) => (true, tail),
        None => (false, body.strip_prefix('+').unwrap_or(body)),
    };
    let digits = match rest.split_once('.') {
        Some((head, tail)) => {
            if tail.is_empty() || !tail.bytes().all(|byte| byte == b'0') {
                return None;
            }
            head
        }
        None => rest,
    };
    if digits.is_empty() || !digits_allowed(digits) {
        return None;
    }
    let cleaned: String = digits.chars().filter(|c| *c != '_').collect();
    if cleaned.len() > 38 {
        return Some(if negative { i64::MIN } else { i64::MAX });
    }
    let value: i128 = cleaned.parse::<i128>().ok()?;
    Some(clamp_i128(if negative { -value } else { value }))
}

/// Whether every character of `digits` is a digit or an underscore between two
/// digits.
fn digits_allowed(digits: &str) -> bool {
    let bytes = digits.as_bytes();
    bytes
        .iter()
        .all(|byte| byte.is_ascii_digit() || *byte == b'_')
        && bytes.iter().enumerate().all(|(index, byte)| {
            *byte != b'_'
                || (index > 0
                    && bytes[index - 1].is_ascii_digit()
                    && bytes.get(index + 1).is_some_and(u8::is_ascii_digit))
        })
}

/// pydantic's lax `float` from a string: surrounding whitespace, underscores
/// between digits, and the words Python's `float()` takes (`inf`, `infinity`,
/// `nan`, any case), so `"5"`, `" 5 "`, `"1_0.5"` and `"-Infinity"` pass while
/// `"0x10"`, `"1e"`, `"1_"` and `"5f"` do not.
fn pyd_float(text: &str) -> Option<f64> {
    let body = text.trim_matches(|c: char| c.is_ascii_whitespace());
    let bytes = body.as_bytes();
    if !bytes.iter().all(|byte| {
        byte.is_ascii_digit()
            || matches!(
                byte,
                b'.' | b'e'
                    | b'E'
                    | b'+'
                    | b'-'
                    | b'_'
                    | b'i'
                    | b'n'
                    | b'f'
                    | b'a'
                    | b't'
                    | b'y'
                    | b'I'
                    | b'N'
                    | b'F'
                    | b'A'
                    | b'T'
                    | b'Y'
            )
    }) {
        return None;
    }
    if bytes.iter().enumerate().any(|(index, byte)| {
        *byte == b'_'
            && !(index > 0
                && bytes[index - 1].is_ascii_digit()
                && bytes.get(index + 1).is_some_and(u8::is_ascii_digit))
    }) {
        return None;
    }
    let cleaned: String = body.chars().filter(|c| *c != '_').collect();
    cleaned.parse::<f64>().ok()
}

/// pydantic's lax `bool` from a string: the accepted words, case-insensitively,
/// with no surrounding whitespace allowed.
fn pyd_bool(text: &str) -> Option<bool> {
    match text.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "y" | "t" | "on" => Some(true),
        "0" | "false" | "no" | "n" | "f" | "off" => Some(false),
        _ => None,
    }
}

/// Saturate an `i128` into `i64`.
fn clamp_i128(value: i128) -> i64 {
    value.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

/// Saturate an integral `f64` into `i64`.
fn clamp_f64(float: f64) -> i64 {
    if float >= i64::MAX as f64 {
        i64::MAX
    } else if float <= i64::MIN as f64 {
        i64::MIN
    } else {
        float as i64
    }
}

/// The validation text Python puts in the tool error: pydantic's count line,
/// then one field line and one message line per failure, in field order.
fn validation_text(name: &str, errors: &[FieldError]) -> String {
    let mut text = format!(
        "{} validation error{} for {name}{ARGUMENTS_SUFFIX}",
        errors.len(),
        if errors.len() == 1 { "" } else { "s" }
    );
    for error in errors {
        text.push('\n');
        text.push_str(&error.field);
        text.push_str("\n  ");
        text.push_str(&error.message);
    }
    text
}

/// Collapse every run of whitespace (spaces, newlines, the docstring
/// indentation) to one space, trimmed at both ends.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The compact form of one tool for `tools/list`: no `outputSchema`, no
/// `title` keyword inside `inputSchema`, every property shaped
/// `{"anyOf": [X, {"type": "null"}], "default": null, ...}` folded into X,
/// and every `description` on one line. `name` and `annotations` stay as
/// they are. This is advertising only: `validate` keeps reading the full
/// stored schema, so what a call accepts and returns does not change.
pub fn compact_tool(tool: &Value) -> Value {
    let mut out = tool.as_object().cloned().unwrap_or_default();
    out.remove("outputSchema");
    if let Some(text) = out.get("description").and_then(Value::as_str).map(one_line) {
        out.insert("description".to_string(), Value::String(text));
    }
    if let Some(schema) = out.get("inputSchema").cloned() {
        out.insert("inputSchema".to_string(), compact_schema(&schema));
    }
    Value::Object(out)
}

/// Compact one schema node: drop the `title` keyword, fold the `X | None`
/// shape, collapse `description` text, and recurse into `properties` values
/// (whose keys are argument names, never titles), into arrays and into every
/// other nested schema. Keys not touched keep their order.
fn compact_schema(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            if let Some(folded) = fold_nullable_anyof(map) {
                return folded;
            }
            let mut out = Map::new();
            for (key, item) in map {
                if key == "title" {
                    continue;
                }
                if key == "description" && item.is_string() {
                    let text = one_line(item.as_str().expect("a string"));
                    out.insert(key.clone(), Value::String(text));
                    continue;
                }
                if key == "properties" && item.is_object() {
                    let mut properties = Map::new();
                    for (name, property) in item.as_object().expect("an object") {
                        properties.insert(name.clone(), compact_schema(property));
                    }
                    out.insert(key.clone(), Value::Object(properties));
                    continue;
                }
                out.insert(key.clone(), compact_schema(item));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(compact_schema).collect()),
        other => other.clone(),
    }
}

/// The folded shape of a property of pydantic's `X | None` form: an `anyOf`
/// with exactly one non-null branch, merged into that branch together with
/// the property's other keys, minus a `"default": null` (non-null defaults
/// stay). `None` when the node is not that shape — an `anyOf` that does not
/// fit, such as the `int | str` union, stays as it is.
fn fold_nullable_anyof(map: &Map<String, Value>) -> Option<Value> {
    let branches = map.get("anyOf").and_then(Value::as_array)?;
    let mut base = None;
    let mut nulls = 0usize;
    for branch in branches {
        if branch.get("type").and_then(Value::as_str) == Some("null") {
            nulls += 1;
        } else if base.is_none() {
            base = Some(branch);
        } else {
            return None;
        }
    }
    if nulls != 1 {
        return None;
    }
    let mut out = match compact_schema(base?) {
        Value::Object(map) => map,
        _ => return None,
    };
    for (key, item) in map {
        if key == "anyOf" || key == "title" {
            continue;
        }
        if key == "default" && item.is_null() {
            continue;
        }
        if key == "description" && item.is_string() {
            let text = one_line(item.as_str().expect("a string"));
            out.insert(key.clone(), Value::String(text));
            continue;
        }
        out.insert(key.clone(), compact_schema(item));
    }
    Some(Value::Object(out))
}

/// The MCP server: the config read at startup, the stored tool data, and the
/// lock that serializes host access the way Python's `threading.Lock` does.
pub struct McpServer {
    /// Shared with the blocking thread that runs each tool call.
    shared: Arc<Shared>,
}

/// What a tool call needs: the config, the tools, and the host lock.
struct Shared {
    /// The `config.toml` every call resolves its profile against.
    config: Arc<Config>,
    /// The 36 tools, parsed once from [`TOOLS_JSON`] in full: validation
    /// reads these schemas.
    tools: Vec<Tool>,
    /// The same tools in the compact form of [`compact_tool`], built once
    /// here and served by `tools/list`.
    compact_tools: Vec<Tool>,
    /// Python's `with lock`: one host operation at a time.
    lock: Mutex<()>,
}

impl McpServer {
    /// The server for `config`, with the tool data of [`TOOLS_JSON`].
    pub fn new(config: Config) -> Self {
        let tools: Vec<Tool> = serde_json::from_str(TOOLS_JSON)
            .expect("src/mcp_tools.json holds Python's tools array");
        let compact_tools = tools
            .iter()
            .map(|tool| {
                let value = compact_tool(&serde_json::to_value(tool).expect("a tool serializes"));
                serde_json::from_value(value).expect("the compact form parses back to a tool")
            })
            .collect();
        McpServer {
            shared: Arc::new(Shared {
                config: Arc::new(config),
                tools,
                compact_tools,
                lock: Mutex::new(()),
            }),
        }
    }
}

impl ServerHandler for McpServer {
    /// The `initialize` result: server `dcsctl` at the crate version, Python's
    /// instructions, and the tools capability. Python also advertises prompts
    /// and resources with empty lists; this server leaves them out.
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::new(ServerCapabilities::builder().enable_tools().build());
        if let Some(tools) = info.capabilities.tools.as_mut() {
            tools.list_changed = Some(false);
        }
        info.server_info = Implementation::new("dcsctl", crate::version());
        info.instructions = Some(INSTRUCTIONS.to_owned());
        info
    }

    /// The 36 tools in the compact form of [`compact_tool`], in the order
    /// the file lists them; calls keep validating against the full
    /// [`Shared::tools`].
    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(
            self.shared.compact_tools.clone(),
        ))
    }

    /// Run one call on a blocking thread, so the runtime keeps reading standard
    /// input while a hook request, a process wait, or a file edit runs.
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let shared = Arc::clone(&self.shared);
        let name = request.name.to_string();
        let arguments = request.arguments.clone().unwrap_or_default();
        let result = tokio::task::spawn_blocking(move || invoke(&shared, &name, &arguments))
            .await
            .map_err(|panic| {
                McpError::new(
                    rmcp::model::ErrorCode::INTERNAL_ERROR,
                    format!("tool worker panicked: {panic}"),
                    None,
                )
            })?;
        Ok(result.into())
    }
}

/// Python's `invoke` plus `_EXPECTED_ERRORS`: validate, resolve the profile, run
/// the operation, and turn an expected failure into an `isError` result whose
/// text is Python's `Error executing tool <name>: <text>`.
fn invoke(shared: &Shared, name: &str, arguments: &Map<String, Value>) -> CallToolResult {
    let Some(tool) = shared.tools.iter().find(|tool| tool.name == name) else {
        return CallToolResult::error(vec![ContentBlock::text(format!("Unknown tool: {name}"))]);
    };
    let prepared = match validate(&model_for(tool), arguments) {
        Ok(prepared) => prepared,
        Err(errors) => {
            return CallToolResult::error(vec![ContentBlock::text(format!(
                "Error executing tool {name}: {}",
                validation_text(name, &errors)
            ))]);
        }
    };
    // The control surface is built per call from the shared config:
    // `control::DcsControl` holds no state beyond it (the CLI builds one per
    // request), and its seam boxes are not `Send`, so it cannot cross into this
    // blocking thread. The lock reproduces Python's `with lock`, so host access
    // stays serialized as it is there.
    let guard = shared.lock.lock().unwrap_or_else(PoisonError::into_inner);
    let outcome = dispatch(&DcsControl::new((*shared.config).clone()), name, &prepared);
    drop(guard);
    match outcome {
        Ok(value) => {
            let text = dumps_text(&value);
            let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
            result.structured_content = Some(value);
            result
        }
        Err(text) => CallToolResult::error(vec![ContentBlock::text(format!(
            "Error executing tool {name}: {text}"
        ))]),
    }
}

/// The `timeout` Python's tool signatures default to.
const DEFAULT_TIMEOUT: f64 = 45.0;

/// Run the operation behind one tool: the three tools that report more than one
/// profile's answer return their own envelope, and every other tool goes through
/// [`routed`].
fn dispatch(control: &DcsControl, name: &str, args: &Map<String, Value>) -> Result<Value, String> {
    match name {
        "dcs_profiles" => Ok(json!({ "profiles": control.profiles().map_err(py_text)? })),
        "dcs_processes" => Ok(json!({ "processes": control.processes().map_err(py_text)? })),
        "dcs_scenario" => {
            scenario::run(control, &args["steps"], string_arg(args, "path")).map_err(py_text)
        }
        _ => routed(control, name, args),
    }
}

/// The tools that route through a profile: resolve it as Python's `invoke` does,
/// forward the same operation, command and arguments, and wrap the result in
/// Python's `{"profile": <name>, "result": <result>}`.
fn routed(control: &DcsControl, name: &str, args: &Map<String, Value>) -> Result<Value, String> {
    let profile = control
        .config
        .profile(profile_name(args))
        .map_err(py_text)?;
    if matches!(name, "dcs_wait" | "dcs_start_mission" | "dcs_time_scale")
        || name.starts_with("dcs_camera_")
    {
        control
            .restore_client_window(&profile, bool_arg(args, "restore"))
            .map_err(py_text)?;
    }
    let result = match name {
        "dcs_status" => control.status(&profile).map_err(py_text)?,
        "dcs_hook_ping" => control.call(&profile, "ping", None).map_err(py_text)?,
        "dcs_pause" => control.call(&profile, "pause", None).map_err(py_text)?,
        "dcs_resume" => control.call(&profile, "unpause", None).map_err(py_text)?,
        "dcs_players" => control
            .call(&profile, "players.list", None)
            .map_err(py_text)?,
        "dcs_chat" => control
            .call(&profile, "chat.send", Some(&chat_args(args)))
            .map_err(py_text)?,
        "dcs_start" => control.start(&profile).map_err(py_text)?,
        "dcs_stop" => control
            .stop(
                &profile,
                bool_arg(args, "force"),
                float_arg(args, "timeout"),
            )
            .map_err(py_text)?,
        "dcs_restart" => control
            .restart(
                &profile,
                bool_arg(args, "force"),
                float_arg(args, "timeout"),
            )
            .map_err(py_text)?,
        "dcs_kick" => control
            .kick(
                &profile,
                int_arg(args, "player_id"),
                string_arg(args, "message"),
            )
            .map_err(py_text)?,
        "dcs_mission_list" => control
            .mission(&profile, "list", None, None, DEFAULT_TIMEOUT)
            .map_err(py_text)?,
        "dcs_mission_load" => control
            .mission_opts(
                &profile,
                "load",
                Some(string_arg(args, "path")),
                None,
                float_arg(args, "timeout"),
                bool_arg(args, "restart"),
            )
            .map_err(py_text)?,
        "dcs_mission_run" => control
            .mission(
                &profile,
                "run",
                None,
                Some(int_arg(args, "index")),
                float_arg(args, "timeout"),
            )
            .map_err(py_text)?,
        "dcs_mission_next" => control
            .mission(&profile, "next", None, None, float_arg(args, "timeout"))
            .map_err(py_text)?,
        "dcs_mission_add" => control
            .mission(
                &profile,
                "add",
                Some(string_arg(args, "path")),
                None,
                DEFAULT_TIMEOUT,
            )
            .map_err(py_text)?,
        "dcs_mission_remove" => control
            .mission(
                &profile,
                "rm",
                None,
                Some(int_arg(args, "index")),
                DEFAULT_TIMEOUT,
            )
            .map_err(py_text)?,
        "dcs_mission_stop" => control
            .mission(&profile, "stop", None, None, DEFAULT_TIMEOUT)
            .map_err(py_text)?,
        "dcs_wait_log" => control
            .wait_log(
                &profile,
                string_arg(args, "pattern"),
                float_arg(args, "timeout"),
                string_arg(args, "file"),
                int_arg(args, "context"),
                bool_arg(args, "from_end"),
            )
            .map_err(py_text)?,
        "dcs_events" => {
            let after_seq = match args.get("after_seq") {
                None | Some(Value::Null) => None,
                Some(v) => Some(
                    v.as_u64()
                        .ok_or_else(|| "after_seq must be a nonnegative integer".to_owned())?,
                ),
            };
            control.events(&profile, after_seq).map_err(py_text)?
        }
        "dcs_wait" => {
            let until: Vec<String> = args
                .get("until")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let after_seq = match args.get("after_seq") {
                None | Some(Value::Null) => None,
                Some(v) => Some(
                    v.as_u64()
                        .ok_or_else(|| "after_seq must be a nonnegative integer".to_owned())?,
                ),
            };
            control
                .wait(&profile, &until, after_seq, float_arg(args, "timeout"))
                .map_err(py_text)?
        }
        "dcs_client_join" => control
            .client_join(
                &profile,
                string_arg(args, "host"),
                &args["port"],
                string_arg(args, "password"),
                float_arg(args, "timeout"),
            )
            .map_err(py_text)?,
        "dcs_client_leave" => control
            .client_leave(&profile, float_arg(args, "timeout"))
            .map_err(py_text)?,
        "dcs_force_slot" => control
            .force_slot(&profile, &args["player"], &args["slot"], &args["side"])
            .map_err(py_text)?,
        "dcs_start_mission" => control
            .start_mission(&profile, float_arg(args, "timeout"), &args["role_row"])
            .map_err(py_text)?,
        "dcs_camera_set" => control
            .camera(&profile, "set", &camera_args(args))
            .map_err(py_text)?,
        "dcs_camera_get" => control
            .camera(&profile, "get", &CameraArgs::default())
            .map_err(py_text)?,
        "dcs_camera_release" => control
            .camera(&profile, "release", &CameraArgs::default())
            .map_err(py_text)?,
        "dcs_camera_view" => control
            .camera(&profile, "view", &camera_view_args(args))
            .map_err(py_text)?,
        "dcs_camera_move" => control
            .camera(&profile, "move", &camera_move_args(args))
            .map_err(py_text)?,
        "dcs_time_scale" => control
            .time_scale(&profile, args.get("factor").and_then(Value::as_f64))
            .map_err(py_text)?,
        "dcs_screenshot" => control
            .screenshot_with(
                &profile,
                string_arg(args, "path"),
                bool_arg(args, "focus"),
                args.get("method").and_then(Value::as_str).unwrap_or("wgc"),
                bool_arg(args, "restore"),
            )
            .map_err(py_text)?,
        "dcs_record_start" => {
            let fps = u32::try_from(args.get("fps").and_then(Value::as_i64).unwrap_or(30))
                .map_err(|_| "fps must be a positive integer".to_owned())?;
            let max_seconds = u32::try_from(
                args.get("max_seconds")
                    .and_then(Value::as_i64)
                    .unwrap_or(600),
            )
            .map_err(|_| "max_seconds must be a positive integer".to_owned())?;
            control
                .record_start(
                    &profile,
                    string_arg(args, "output"),
                    fps,
                    max_seconds,
                    bool_arg(args, "restore"),
                )
                .map_err(py_text)?
        }
        "dcs_record_stop" => control
            .record_stop(&profile, args.get("id").and_then(Value::as_str))
            .map_err(py_text)?,
        "dcs_record" => {
            let seconds = args.get("seconds").and_then(Value::as_f64);
            let until: Vec<String> = args
                .get("until")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let timeout = args.get("timeout").and_then(Value::as_f64).unwrap_or(45.0);
            let fps = u32::try_from(args.get("fps").and_then(Value::as_i64).unwrap_or(30))
                .map_err(|_| "fps must be a positive integer".to_owned())?;
            let max_seconds = u32::try_from(
                args.get("max_seconds")
                    .and_then(Value::as_i64)
                    .unwrap_or(600),
            )
            .map_err(|_| "max_seconds must be a positive integer".to_owned())?;
            control
                .record(
                    &profile,
                    string_arg(args, "output"),
                    seconds,
                    &until,
                    timeout,
                    fps,
                    max_seconds,
                    bool_arg(args, "restore"),
                )
                .map_err(py_text)?
        }
        "dcs_hooks_install" => control
            .hooks_install(&profile, &file_pairs(args))
            .map_err(py_text)?,
        "dcs_hooks_restore" => control.hooks_restore(&profile).map_err(py_text)?,
        "dcs_mission_list_add" => control
            .mission_list_edit(&profile, "add", Some(string_arg(args, "path")), None)
            .map_err(py_text)?,
        "dcs_mission_list_remove" => control
            .mission_list_edit(&profile, "rm", None, Some(int_arg(args, "index")))
            .map_err(py_text)?,
        "dcs_mission_list_restore" => control.mission_list_restore(&profile).map_err(py_text)?,
        "dcs_lua" => trial::exec(control, &profile, args).map_err(py_text)?,
        "dcs_lua_trial" => {
            let options = trial::options_from_args(args).map_err(py_text)?;
            trial::run(control, &profile, &options).map_err(py_text)?
        }
        _ => return Err(format!("Unknown tool: {name}")),
    };
    Ok(pyfmt::object(vec![
        ("profile".to_owned(), json!(profile.name)),
        ("result".to_owned(), result),
    ]))
}

/// The text Python's `ToolError(str(exc))` carries for an expected failure.
fn py_text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

/// The `profile` argument, with Python's `None` for an omitted or `null` one.
fn profile_name(args: &Map<String, Value>) -> Option<&str> {
    args.get("profile").and_then(Value::as_str)
}

/// A validated `str` argument.
fn string_arg<'a>(args: &'a Map<String, Value>, key: &str) -> &'a str {
    args.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// A validated `int` argument.
fn int_arg(args: &Map<String, Value>, key: &str) -> i64 {
    args.get(key).and_then(Value::as_i64).unwrap_or_default()
}

/// A validated `bool` argument.
fn bool_arg(args: &Map<String, Value>, key: &str) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// The `chat.send` arguments Python builds: the message, and `all` always true.
fn chat_args(args: &Map<String, Value>) -> Value {
    pyfmt::object(vec![
        ("message".to_owned(), json!(string_arg(args, "message"))),
        ("all".to_owned(), json!(true)),
    ])
}

/// `control::CameraArgs` for `dcs_camera_set`: the vectors pass through
/// unchanged, so `100` stays `100`, and an omitted `target`/`forward`/`zoom_steps`
/// is Python's `None`.
fn camera_args(args: &Map<String, Value>) -> CameraArgs {
    CameraArgs {
        position: args.get("position").cloned(),
        target: args.get("target").cloned(),
        forward: args.get("forward").cloned(),
        zoom: None,
        zoom_steps: args.get("zoom_steps").cloned(),
        ..CameraArgs::default()
    }
}

/// `control::CameraArgs` for `dcs_camera_view`.
fn camera_view_args(args: &Map<String, Value>) -> CameraArgs {
    CameraArgs {
        view: args.get("view").cloned(),
        unit: args.get("unit").cloned(),
        ..CameraArgs::default()
    }
}

/// `control::CameraArgs` for `dcs_camera_move`.
fn camera_move_args(args: &Map<String, Value>) -> CameraArgs {
    CameraArgs {
        yaw: args.get("yaw").cloned(),
        pitch: args.get("pitch").cloned(),
        zoom: args.get("zoom").cloned(),
        distance: args.get("distance").cloned(),
        ..CameraArgs::default()
    }
}

/// `dcs_hooks_install`'s `files` object as the destination-to-source pairs
/// `control::hooks_install` takes, in the call's order.
fn file_pairs(args: &Map<String, Value>) -> Vec<(String, String)> {
    args.get("files")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .map(|(destination, source)| {
                    (
                        destination.clone(),
                        source.as_str().unwrap_or_default().to_owned(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// What an option token resolved to in this two-option parser.
enum Found {
    /// `-h`/`--help`, with the value glued to it when the call gave one.
    Help(Option<String>),
    /// `-c`/`--config`, with the value glued to it (`--config=x`, `-cx`).
    Config(Option<String>),
    /// Several option strings share the prefix, as argparse reports.
    Ambiguous(Vec<String>),
    /// Nothing this parser knows, so the token becomes an extra.
    Unknown,
}

/// The option strings in the order Python's parser adds them, flagged by which
/// option they are.
const OPTION_STRINGS: [(&str, bool); 4] = [
    ("-h", false),
    ("--help", false),
    ("-c", true),
    ("--config", true),
];

/// Resolve `token` the way argparse's `_parse_optional` does: the exact string,
/// then the part before an `=`, then (all parsers here allow abbreviations)
/// unique prefixes, including a value glued to a short option (`-cfoo`).
fn resolve(token: &str) -> Found {
    let found = |name: &str, explicit: Option<String>| {
        if matches!(name, "-c" | "--config") {
            Found::Config(explicit)
        } else {
            Found::Help(explicit)
        }
    };
    if let Some((name, _)) = OPTION_STRINGS.iter().find(|(name, _)| *name == token) {
        return found(name, None);
    }
    if token == "--" {
        // argparse reserves a lone `--`; with no positional to fill it stays an
        // extra, which is what Python reports.
        return Found::Unknown;
    }
    if token.starts_with("--") {
        let (prefix, explicit) = match token.split_once('=') {
            Some((prefix, value)) => (prefix, Some(value.to_owned())),
            None => (token, None),
        };
        let matches: Vec<String> = OPTION_STRINGS
            .iter()
            .filter(|(name, _)| name.starts_with(prefix))
            .map(|(name, _)| (*name).to_owned())
            .collect();
        return match matches.as_slice() {
            [] => Found::Unknown,
            [one] => found(one, explicit),
            _ => Found::Ambiguous(matches),
        };
    }
    // A single dash: the option string of the first two characters, with the
    // rest of the token as its value (`-cx`, and `-c=x` after the `=` is eaten).
    let short = &token[..2.min(token.len())];
    let glued = token.get(2..).map(str::to_owned);
    let glued = glued.map(|text| {
        text.strip_prefix('=')
            .map_or(text.clone(), |rest| rest.to_owned())
    });
    match OPTION_STRINGS.iter().find(|(name, _)| *name == short) {
        Some((name, _)) => found(name, glued),
        None => match OPTION_STRINGS
            .iter()
            .find(|(name, _)| name.starts_with(token))
        {
            Some((name, _)) => found(name, None),
            None => Found::Unknown,
        },
    }
}

/// Python's text-mode rule for what starts an option: a leading `-`, more than
/// one character, no space, and not a negative number.
fn is_option_like(token: &str) -> bool {
    let Some(rest) = token.strip_prefix('-') else {
        return false;
    };
    if rest.is_empty() || token.contains(' ') {
        return false;
    }
    !is_negative_number(token)
}

/// Whether `token` reads as a negative number, which argparse hands to a
/// positional rather than treating as an option.
fn is_negative_number(token: &str) -> bool {
    let all_digits =
        |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let body = &token[1..];
    all_digits(body)
        || body.split_once('.').is_some_and(|(head, tail)| {
            head.bytes().all(|byte| byte.is_ascii_digit()) && all_digits(tail)
        })
}

/// Python's `parser.error`: the usage block, then `<prog>: error: <message>`, on
/// standard error, with exit code 2.
fn usage_error(err: &mut dyn Write, message: &str) -> i32 {
    let _ = writeln!(err, "{USAGE}{PROG}: error: {message}");
    2
}

/// Parse `argv` (without the program name) as Python's parser does: `-h`/`--help`
/// and `-c`/`--config`, with prefix matching, `--config=value`, a value glued to
/// the short option, the last `-c` winning, and unknown names collected for one
/// `unrecognized arguments` line. `Ok` is the config path; `Err` is the exit code
/// of an early exit: 0 for the help text, 2 for a usage error.
fn parse(argv: &[String], out: &mut dyn Write, err: &mut dyn Write) -> Result<Option<String>, i32> {
    let mut config: Option<String> = None;
    let mut extras: Vec<String> = Vec::new();
    let mut index = 0usize;
    while index < argv.len() {
        let token = &argv[index];
        index += 1;
        if !is_option_like(token) {
            extras.push(token.clone());
            continue;
        }
        match resolve(token) {
            Found::Unknown => extras.push(token.clone()),
            Found::Ambiguous(names) => {
                return Err(usage_error(
                    err,
                    &format!("ambiguous option: {token} could match {}", names.join(", ")),
                ));
            }
            Found::Help(explicit) => {
                if let Some(text) = explicit {
                    return Err(usage_error(
                        err,
                        &format!(
                            "argument -h/--help: ignored explicit argument {}",
                            pyfmt::repr_str(&text)
                        ),
                    ));
                }
                let _ = write!(out, "{HELP}");
                return Err(0);
            }
            Found::Config(explicit) => {
                let value = match explicit {
                    Some(value) => value,
                    None => match argv.get(index) {
                        // argparse takes the next token unless it opens an option.
                        Some(next) if next != "--" && !is_option_like(next) => {
                            index += 1;
                            next.clone()
                        }
                        _ => {
                            return Err(usage_error(
                                err,
                                "argument -c/--config: expected one argument",
                            ));
                        }
                    },
                };
                config = Some(value);
            }
        }
    }
    if !extras.is_empty() {
        return Err(usage_error(
            err,
            &format!("unrecognized arguments: {}", extras.join(" ")),
        ));
    }
    Ok(config)
}

/// The binary's entry point: the real arguments, the real streams, and a real
/// `DcsControl`.
///
/// Startup text is buffered because the transport takes standard output from
/// then on: `tokio::io::stdout()` writes through a background task that takes
/// the process-wide standard output lock, so that lock has to be released
/// before `serve` starts, or every protocol message deadlocks.
pub fn main() -> i32 {
    let argv: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let mut out: Vec<u8> = Vec::new();
    let mut err: Vec<u8> = Vec::new();
    let prepared = prepare(&argv, &mut Crlf(&mut out), &mut Crlf(&mut err));
    write_all(std::io::stdout().lock(), &out);
    write_all(std::io::stderr().lock(), &err);
    match prepared {
        Ok(config) => serve(config),
        Err(code) => code,
    }
}

/// Write `bytes` to `stream` and flush it, ignoring stream failures.
fn write_all(mut stream: impl Write, bytes: &[u8]) {
    let _ = stream.write_all(bytes);
    let _ = stream.flush();
}

/// Parse `argv` and load the config, writing startup text to `out` and `err`.
///
/// The order is Python's `main()`: parse first, so the help text and usage
/// errors need no config; then `config::load`. `Ok(config)` means serve;
/// `Err(code)` is the exit code for that path, matching Python: 0 for the help
/// text, 1 for a config error, 2 for a usage error.
pub fn prepare(argv: &[String], out: &mut dyn Write, err: &mut dyn Write) -> Result<Config, i32> {
    let config_path = parse(argv, out, err)?;
    match Config::load(config_path.as_deref()) {
        Ok(config) => Ok(config),
        Err(error) => {
            let _ = writeln!(err, "{PROG}: {error}");
            Err(1)
        }
    }
}

/// Parse `argv`, load the config, and serve the stdio transport.
///
/// Exit codes match Python: 0 for the help text and a session that ran to end
/// of input, 1 for a config error, 2 for a usage error. Nothing but protocol
/// messages reaches standard output after the transport starts.
pub fn run(argv: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    match prepare(argv, out, err) {
        Ok(config) => serve(config),
        Err(code) => code,
    }
}

/// Serve until standard input closes, on a current-thread runtime so the
/// transport keeps reading while tool calls run on blocking threads.
fn serve(config: Config) -> i32 {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = std::io::stderr().write_all(format!("{PROG}: {error}\n").as_bytes());
            return 1;
        }
    };
    let handler = McpServer::new(config);
    runtime.block_on(async move {
        match handler.serve(rmcp::transport::stdio()).await {
            Ok(running) => {
                let _reason = running.waiting().await;
                0
            }
            Err(error) => {
                // Python lets a transport failure escape as a traceback; the
                // text here is one line on standard error, and stdout stays clean.
                let _ = std::io::stderr().write_all(format!("{PROG}: {error}\n").as_bytes());
                1
            }
        }
    })
}

#[cfg(test)]
mod tests {
    //! The stored tool data and its compact `tools/list` form, argument
    //! validation, profile routing, the values reaching each `control`
    //! operation (read at the seams, below `control`), and startup.

    use super::*;
    use crate::client::HookError;
    use crate::control::tests::{running_row, slashes, Rig};
    use crate::testutil::{temp_dir, TempDir};
    use rmcp::model::ToolAnnotations;
    use std::fs;
    use std::time::Duration;

    /// The fixture's `serverSettings.lua`: two missions, one list, current 1.
    const SETTINGS: &str = "cfg = \n{\n\t[\"description\"] = \"\",\n\t[\"missionList\"] = \n\t{\n\
        \t\t[1] = \"C:\\\\missions\\\\one.miz\",\n\t\t[2] = \"C:\\\\missions\\\\two.miz\",\n\
        \t}, -- end of [\"missionList\"]\n\t[\"listStartIndex\"] = 1,\n\t[\"current\"] = 1,\n} -- end of cfg\n";

    /// Python's `tests/test_mcp.py` `setUp` config: a `server` and a `client`
    /// profile behind `secret-mcp-token`, with a `serverSettings.lua` and both
    /// logs, and both exes present so process work reaches the fake host.
    fn config(label: &str) -> (TempDir, Config) {
        let tmp = temp_dir(label);
        let dir = tmp.0.clone();
        fs::create_dir_all(dir.join("install/bin")).unwrap();
        fs::write(dir.join("install/bin/DCS_server.exe"), b"DCS").unwrap();
        fs::create_dir_all(dir.join("client")).unwrap();
        fs::write(dir.join("client/DCS.exe"), b"DCS").unwrap();
        fs::create_dir_all(dir.join("DCS.Test/Config")).unwrap();
        fs::create_dir_all(dir.join("DCS.Test/Logs")).unwrap();
        fs::create_dir_all(dir.join("DCS/Logs")).unwrap();
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("DCS.Test/Config/serverSettings.lua"), SETTINGS).unwrap();
        fs::write(
            dir.join("DCS.Test/Logs/dcs.log"),
            "2026-11-02 10:00:00.000 INFO    APP: start\n2026-11-02 10:00:01.000 INFO    APP: server ready\n",
        )
        .unwrap();
        fs::write(
            dir.join("DCS/Logs/dcs.log"),
            "2026-11-02 10:00:00.000 INFO    APP: client log\n",
        )
        .unwrap();
        fs::write(dir.join("src/test.lua"), "-- test hook\n").unwrap();
        let source = format!(
            "default_profile = \"server\"\n\n[dcs]\ninstall = \"{install}\"\nsaved_games = \"{saved}\"\n\n\
             [hook]\nhost = \"127.0.0.1\"\nport = 3\ntoken = \"secret-mcp-token\"\n\n\
             [profiles.server]\nwritedir = \"DCS.Test\"\n\n[profiles.client]\nkind = \"client\"\n\
             writedir = \"DCS\"\nexe = \"{exe}\"\nport = 4\n",
            install = slashes(&dir.join("install")),
            saved = slashes(&dir),
            exe = slashes(&dir.join("client/DCS.exe")),
        );
        let loaded = Config::from_value(&toml::from_str(&source).expect("fixture TOML parses"));
        (tmp, loaded)
    }

    /// A rig on the fixture config whose process host reports nothing running.
    fn rig(label: &str) -> (TempDir, Rig) {
        let (tmp, config) = config(label);
        (tmp, Rig::new(config, vec![]))
    }

    /// A rig on the fixture config whose process host reports the default
    /// profile running as PID 42 for each of the next `asks` lookups.
    fn rig_running(label: &str, asks: usize) -> (TempDir, Rig) {
        let (tmp, config) = config(label);
        let row = running_row(&config.profile(None).expect("the default profile"));
        (tmp, Rig::new(config, vec![row; asks]))
    }

    /// The stored tool definitions, as `McpServer::new` parses them.
    fn tools() -> Vec<Tool> {
        serde_json::from_str(TOOLS_JSON).expect("src/mcp_tools.json holds Python's tools array")
    }

    /// Arguments run through pydantic's model, as `invoke` prepares them.
    fn prepared(name: &str, arguments: Value) -> Map<String, Value> {
        let tool = tools()
            .into_iter()
            .find(|t| t.name == name)
            .expect("a known tool");
        let given = arguments.as_object().expect("an object of arguments");
        validate(&model_for(&tool), given)
            .unwrap_or_else(|errors| panic!("{name} rejected: {}", validation_text(name, &errors)))
    }

    /// The field paths a call is rejected for, in pydantic's order.
    fn rejects(name: &str, arguments: Value) -> Vec<String> {
        let tool = tools()
            .into_iter()
            .find(|t| t.name == name)
            .expect("a known tool");
        let given = arguments.as_object().expect("an object of arguments");
        let errors =
            validate(&model_for(&tool), given).expect_err(&format!("{name} accepted {arguments}"));
        errors.iter().map(|error| error.field.clone()).collect()
    }

    /// Python's `test_discovery_schemas_annotations_and_no_external_effects`.
    #[test]
    fn test_discovery_schemas_and_annotations_make_no_host_calls() {
        let (_tmp, rig) = rig("mcp-discovery");
        let server = McpServer::new(rig.control.config.clone());
        let tools = &server.shared.tools;
        assert_eq!(
            tools.len(),
            44,
            "the 34 Python tools plus two Lua trial tools, two camera tools, two event tools, three record tools, and the time-scale tool"
        );
        let tool = |name: &str| {
            tools
                .iter()
                .find(|tool| tool.name == name)
                .expect("a known tool")
                .clone()
        };
        let hint = |name: &str, key: fn(&ToolAnnotations) -> Option<bool>| {
            key(tool(name).annotations.as_ref().expect("annotations"))
        };
        assert_eq!(hint("dcs_status", |a| a.read_only_hint), Some(true));
        assert_eq!(hint("dcs_camera_get", |a| a.read_only_hint), Some(true));
        assert_eq!(hint("dcs_camera_set", |a| a.destructive_hint), Some(true));
        assert_eq!(hint("dcs_mission_load", |a| a.destructive_hint), Some(true));
        let camera = tool("dcs_camera_set");
        let required = camera.input_schema.get("required").expect("required");
        assert!(required.as_array().unwrap().contains(&json!("position")));
        let properties = camera
            .input_schema
            .get("properties")
            .expect("properties")
            .as_object()
            .unwrap();
        assert!(properties.contains_key("zoom_steps"));
        assert!(!properties.contains_key("zoom"));
        let screenshot = tool("dcs_screenshot");
        let focus = &screenshot.input_schema["properties"]["focus"];
        assert_eq!(focus.get("default"), Some(&json!(false)));
        assert_eq!(
            tool("dcs_mission_load").input_schema.get("required"),
            Some(&json!(["path"]))
        );
        let status = tool("dcs_status");
        assert!(status.input_schema["properties"]
            .as_object()
            .unwrap()
            .contains_key("profile"));
        // Discovery touches nothing outside the process.
        assert!(rig.hook.calls().is_empty());
        assert!(rig.hook.probes.borrow().is_empty());
        assert!(rig.host.spawns.borrow().is_empty());
        assert_eq!(rig.capture.calls(), 0);
    }

    /// The compaction of `compact_tool`: the nullable property folds, a
    /// non-null default stays, nested `title` keywords drop, a property
    /// named `title` stays, a non-matching `anyOf` stays, descriptions
    /// collapse, and `outputSchema` is gone.
    #[test]
    fn test_compact_tool_shape() {
        let compact = compact_tool(&json!({
            "name": "demo",
            "description": "Line one.\n\n        Line two.\n        ",
            "inputSchema": {
                "title": "demoArguments",
                "type": "object",
                "properties": {
                    "profile": {
                        "anyOf": [{"type": "string"}, {"type": "null"}],
                        "default": null,
                        "title": "Profile"
                    },
                    "target": {
                        "anyOf": [
                            {"type": "object", "additionalProperties": {"type": "number"}, "title": "Target"},
                            {"type": "null"}
                        ],
                        "default": null,
                        "title": "Target"
                    },
                    "focus": {"default": false, "title": "Focus", "type": "boolean"},
                    "zoom_steps": {
                        "anyOf": [{"type": "integer"}, {"type": "null"}],
                        "default": 45,
                        "title": "ZoomSteps"
                    },
                    "title": {"type": "string", "title": "Title"},
                    "player": {"anyOf": [{"type": "integer"}, {"type": "string"}], "title": "Player"},
                    "steps": {
                        "items": {
                            "title": "Step",
                            "type": "object",
                            "properties": {
                                "operation": {
                                    "description": "A   b\n    c",
                                    "title": "Operation",
                                    "type": "string"
                                }
                            }
                        },
                        "title": "Steps",
                        "type": "array"
                    }
                },
                "required": ["title"]
            },
            "outputSchema": {
                "type": "object",
                "additionalProperties": true,
                "title": "demoDictOutput"
            },
            "annotations": {"readOnlyHint": true}
        }));
        assert!(
            compact.get("outputSchema").is_none(),
            "no outputSchema is advertised"
        );
        assert_eq!(compact["description"], json!("Line one. Line two."));
        assert_eq!(compact["name"], json!("demo"));
        assert_eq!(compact["annotations"], json!({"readOnlyHint": true}));
        let schema = compact["inputSchema"].as_object().expect("a schema");
        assert!(schema.get("title").is_none(), "the schema title is gone");
        assert_eq!(schema["required"], json!(["title"]));
        assert_eq!(schema["type"], json!("object"));
        let properties = schema["properties"].as_object().expect("properties");
        assert_eq!(
            properties["profile"],
            json!({"type": "string"}),
            "the nullable property folds into its one non-null branch"
        );
        assert_eq!(
            properties["target"],
            json!({"type": "object", "additionalProperties": {"type": "number"}}),
            "the nullable object folds and the branch's title goes too"
        );
        assert_eq!(
            properties["focus"],
            json!({"default": false, "type": "boolean"}),
            "a non-null default stays"
        );
        assert_eq!(
            properties["zoom_steps"],
            json!({"default": 45, "type": "integer"}),
            "a folded property keeps a non-null default"
        );
        assert_eq!(
            properties["title"],
            json!({"type": "string"}),
            "a property named title stays; its own title keyword goes"
        );
        assert_eq!(
            properties["player"],
            json!({"anyOf": [{"type": "integer"}, {"type": "string"}]}),
            "the int | str anyOf does not fit the pattern and stays"
        );
        let steps = &properties["steps"];
        assert!(steps.get("title").is_none(), "nested titles drop");
        assert!(steps["items"].get("title").is_none(), "items titles drop");
        assert_eq!(
            steps["items"]["properties"]["operation"],
            json!({"description": "A b c", "type": "string"}),
            "nested descriptions collapse"
        );
    }

    /// No object below a schema carries a `title` keyword; keys of a
    /// `properties` map are argument names, never keywords, and are not
    /// checked.
    fn assert_no_schema_title(value: &Value) {
        match value {
            Value::Object(map) => {
                for (key, item) in map {
                    assert_ne!(key.as_str(), "title", "a schema title survived");
                    if key == "properties" && item.is_object() {
                        for property in item.as_object().expect("properties").values() {
                            assert_no_schema_title(property);
                        }
                    } else {
                        assert_no_schema_title(item);
                    }
                }
            }
            Value::Array(items) => {
                for item in items {
                    assert_no_schema_title(item);
                }
            }
            _ => {}
        }
    }

    /// `tools/list` as served: the compact form of all 36 tools, under
    /// 16500 bytes of compact JSON (about 16.1K on 2026-11-10, from 24.2K
    /// in full), with no `outputSchema`,
    /// no `title` keyword in any `inputSchema`, the nullable `profile`
    /// folded, `dcs_camera_set`'s `target` folded, and every description
    /// on one line. The full and compact tools-array byte counts print
    /// for the job report.
    #[test]
    fn test_served_tools_list_is_compact() {
        let (_tmp, rig) = rig("mcp-compact");
        let server = McpServer::new(rig.control.config.clone());
        let full = serde_json::to_string(&server.shared.tools).expect("the full tools serialize");
        let served = serde_json::to_string(&server.shared.compact_tools)
            .expect("the compact tools serialize");
        eprintln!(
            "tools array bytes: full {}, compact {}",
            full.len(),
            served.len()
        );
        assert!(
            served.len() < 21000,
            "tools/list is {} bytes of compact JSON",
            served.len()
        );
        let compact: Vec<Value> = serde_json::from_str(&served).expect("the served tools parse");
        assert_eq!(compact.len(), 44);
        for tool in &compact {
            let name = tool["name"].as_str().expect("a name");
            assert!(
                tool.get("outputSchema").is_none(),
                "{name} advertises an outputSchema"
            );
            let description = tool["description"].as_str().expect("a description");
            assert_eq!(
                description,
                one_line(description),
                "{name} advertises a multiline description"
            );
            assert_no_schema_title(&tool["inputSchema"]);
        }
        let status = compact
            .iter()
            .find(|tool| tool["name"] == "dcs_status")
            .expect("dcs_status");
        assert_eq!(
            status["inputSchema"]["properties"]["profile"],
            json!({"type": "string"}),
            "the nullable profile folds as served"
        );
        let camera = compact
            .iter()
            .find(|tool| tool["name"] == "dcs_camera_set")
            .expect("dcs_camera_set");
        assert_eq!(
            camera["inputSchema"]["properties"]["target"],
            json!({"type": "object", "additionalProperties": {"type": "number"}}),
            "the nullable object folds as served"
        );
    }

    /// The `initialize` result: Python's server info and instructions. Python
    /// also advertised empty prompts and resources, which this server omits.
    #[test]
    fn test_get_info_is_python_initialize_result() {
        let (_tmp, rig) = rig("mcp-get-info");
        let info = McpServer::new(rig.control.config.clone()).get_info();
        assert_eq!(info.server_info.name, "dcsctl");
        assert_eq!(info.server_info.version, crate::version());
        assert_eq!(info.instructions.as_deref(), Some(INSTRUCTIONS));
        assert_eq!(
            info.capabilities
                .tools
                .as_ref()
                .and_then(|t| t.list_changed),
            Some(false)
        );
        assert!(info.capabilities.prompts.is_none());
        assert!(info.capabilities.resources.is_none());
    }

    /// Python's `test_profiles_are_structured_and_no_stdout_or_credentials`.
    #[test]
    fn test_profiles_are_structured_without_credentials() {
        let (_tmp, rig) = rig("mcp-profiles");
        let result = dispatch(&rig.control, "dcs_profiles", &Map::new()).expect("profiles");
        let names: Vec<&str> = result["profiles"]
            .as_array()
            .expect("a profile list")
            .iter()
            .map(|profile| profile["name"].as_str().expect("a name"))
            .collect();
        assert_eq!(names, ["client", "server"]);
        assert!(!serde_json::to_string(&result)
            .unwrap()
            .contains("secret-mcp-token"));
        assert!(!dumps_text(&result).contains("secret-mcp-token"));
        // Nothing is written to standard output: `dumps_text` is a value.
        assert!(rig.hook.calls().is_empty());
        assert!(rig.host.spawns.borrow().is_empty());
    }

    /// Python's `test_default_and_explicit_profile_routing`, read at the hook
    /// seam: the token and command of each request.
    #[test]
    fn test_default_and_explicit_profile_routing() {
        let (_tmp, rig) = rig("mcp-routing");
        rig.hook.always(json!({"paused": true}));
        let paused =
            dispatch(&rig.control, "dcs_pause", &prepared("dcs_pause", json!({}))).expect("pause");
        assert_eq!(paused["profile"], "server");
        assert_eq!(paused["result"], json!({"paused": true}));
        let calls = rig.hook.calls();
        assert_eq!(calls.last().expect("one call").token, "secret-mcp-token");
        assert_eq!(calls.last().expect("one call").cmd, "pause");
        let resumed = dispatch(
            &rig.control,
            "dcs_resume",
            &prepared("dcs_resume", json!({"profile": "client"})),
        )
        .expect("resume");
        assert_eq!(resumed["profile"], "client");
        let calls = rig.hook.calls();
        assert_eq!(calls.last().expect("two calls").cmd, "unpause");
        assert_eq!(calls.last().expect("two calls").port, 4);
    }

    /// The invalid-argument part of Python's
    /// `test_invalid_arguments_unknown_profiles_and_hook_errors`: pydantic's
    /// lax rules, and the field paths it reports.
    #[test]
    fn test_invalid_arguments_are_rejected_before_any_lookup() {
        for (tool, arguments, fields) in [
            ("dcs_mission_load", json!({}), vec!["path"]),
            ("dcs_mission_run", json!({"index": "wrong"}), vec!["index"]),
            ("dcs_mission_run", json!({"index": 2.5}), vec!["index"]),
            ("dcs_chat", json!({"message": 5}), vec!["message"]),
            ("dcs_stop", json!({"force": "maybe"}), vec!["force"]),
            ("dcs_stop", json!({"timeout": "abc"}), vec!["timeout"]),
            (
                "dcs_camera_set",
                json!({"position": {"x": "abc"}}),
                vec!["position.x"],
            ),
            (
                "dcs_scenario",
                json!({"steps": [5]}),
                vec!["steps.0", "path"],
            ),
            ("dcs_scenario", json!({"path": "s.json"}), vec!["steps"]),
            (
                "dcs_force_slot",
                json!({"player": 2.5, "slot": "101_2"}),
                vec!["player.int", "player.str"],
            ),
            (
                "dcs_hooks_install",
                json!({"files": {"a": 5}}),
                vec!["files.a"],
            ),
            ("dcs_kick", json!({"message": "bye"}), vec!["player_id"]),
        ] {
            assert_eq!(
                rejects(tool, arguments.clone()),
                fields,
                "{tool} {arguments}"
            );
        }
    }

    /// The profile, kind and hook-failure part of Python's
    /// `test_invalid_arguments_unknown_profiles_and_hook_errors`.
    #[test]
    fn test_unknown_profile_and_hook_errors_are_expected_failures() {
        let (_tmp, rig) = rig("mcp-errors");
        rig.hook.always(json!({"verified": true}));
        for tool in ["dcs_status", "dcs_start", "dcs_hook_ping"] {
            let arguments = prepared(tool, json!({"profile": "missing"}));
            let error = dispatch(&rig.control, tool, &arguments).expect_err("unknown profile");
            assert!(
                error.starts_with("unknown profile 'missing'; known profiles: client, server"),
                "{tool}: {error}"
            );
        }
        // Server-only tools reject a client profile, and vice versa; the text
        // is `control`'s, which `invoke` prefixes with Python's `ToolError`.
        for (tool, arguments, text) in [
            (
                "dcs_mission_list",
                json!({"profile": "client"}),
                "mission lists are server-only",
            ),
            (
                "dcs_kick",
                json!({"profile": "client", "player_id": 2}),
                "kick requires a server profile",
            ),
            (
                "dcs_client_join",
                json!({"profile": "server", "host": "host"}),
                "client join requires a client profile",
            ),
        ] {
            let error = dispatch(&rig.control, tool, &prepared(tool, arguments))
                .expect_err("kind mismatch");
            assert!(error.starts_with(text), "{tool}: {error}");
        }
        // Stopping a server that is not running, and a hook that is offline.
        let error = dispatch(
            &rig.control,
            "dcs_stop",
            &prepared("dcs_stop", json!({"timeout": 0})),
        )
        .expect_err("not running");
        assert!(!error.is_empty());
        rig.hook.reply(Err(HookError::Unreachable {
            host: "127.0.0.1".to_owned(),
            port: 3,
            reason: "fixture hook offline".to_owned(),
        }));
        let error = dispatch(&rig.control, "dcs_pause", &prepared("dcs_pause", json!({})))
            .expect_err("hook offline");
        assert!(error.contains("fixture hook offline"), "{error}");
        assert_eq!(
            format!("Error executing tool dcs_pause: {error}")
                .lines()
                .next()
                .unwrap(),
            "Error executing tool dcs_pause: no response from hook at 127.0.0.1:3 (fixture hook offline). Is this DCS profile running with the hook installed?"
        );
    }

    /// The harness tools' hook part of Python's
    /// `test_harness_tools_forward_structured_arguments`: the exact command and
    /// arguments of every request, read at the hook seam.
    #[test]
    fn test_hook_tools_forward_their_exact_arguments() {
        let (_tmp, rig) = rig("mcp-hook-forward");
        rig.hook.always(json!({"verified": true}));
        let cases: Vec<(&str, Value, &str, Option<Value>)> = vec![
            ("dcs_hook_ping", json!({}), "ping", None),
            ("dcs_pause", json!({}), "pause", None),
            ("dcs_resume", json!({"profile": "server"}), "unpause", None),
            (
                "dcs_players",
                json!({"profile": "server"}),
                "players.list",
                None,
            ),
            (
                "dcs_chat",
                json!({"message": "hello", "profile": "server"}),
                "chat.send",
                Some(json!({"message": "hello", "all": true})),
            ),
            (
                "dcs_kick",
                json!({"player_id": 2, "message": "bye", "profile": "server"}),
                "players.kick",
                Some(json!({"id": 2, "message": "bye"})),
            ),
            (
                "dcs_force_slot",
                json!({"player": 2, "slot": "101_2", "profile": "server"}),
                "players.force_slot",
                Some(json!({"player": 2, "slot": "101_2", "side": 2})),
            ),
            (
                "dcs_camera_get",
                json!({"profile": "client"}),
                "camera.get",
                Some(json!({})),
            ),
            (
                "dcs_camera_release",
                json!({"profile": "client"}),
                "camera.release",
                Some(json!({})),
            ),
            (
                "dcs_camera_set",
                json!({"profile": "client", "position": {"x": 1, "y": 2, "z": 3},
                       "forward": {"x": 1, "y": 0, "z": 0}, "zoom_steps": 18}),
                "camera.zoom",
                None,
            ),
        ];
        for (tool, arguments, command, args) in cases {
            let result = dispatch(&rig.control, tool, &prepared(tool, arguments.clone()))
                .unwrap_or_else(|error| panic!("{tool}: {error}"));
            assert_eq!(result["result"], json!({"verified": true}), "{tool}");
            let calls = rig.hook.calls();
            let last = calls.last().expect("one hook call");
            assert_eq!(last.cmd, command, "{tool}");
            if !args.is_none() {
                assert_eq!(last.args, args, "{tool}");
            }
        }
        // The camera zoom request carries the coerced vector and the step count.
        let last = rig.hook.calls().last().cloned().expect("the zoom call");
        let args = last.args.expect("zoom arguments");
        assert_eq!(args["position"], json!({"x": 1.0, "y": 2.0, "z": 3.0}));
        assert_eq!(args["forward"], json!({"x": 1.0, "y": 0.0, "z": 0.0}));
        assert_eq!(args["zoom_steps"], json!(18));
        assert_eq!(last.timeout, Duration::from_secs(30));
    }

    /// `dcs_time_scale` reads with no factor (or `null`), sets with a number,
    /// refuses a server profile and a non-positive factor before the hook, and
    /// advertises a compact `number | null` factor.
    #[test]
    fn restore_schema_routes_boolean() {
        for name in [
            "dcs_wait",
            "dcs_start_mission",
            "dcs_time_scale",
            "dcs_camera_set",
            "dcs_camera_get",
            "dcs_camera_release",
            "dcs_camera_view",
            "dcs_camera_move",
        ] {
            let mut args = json!({"profile": "client", "restore": true});
            match name {
                "dcs_wait" => {
                    args["until"] = json!([]);
                }
                "dcs_camera_set" => {
                    args["position"] = json!({"x":1,"y":2,"z":3});
                    args["target"] = json!({"x":4,"y":5,"z":6});
                }
                "dcs_camera_view" => {
                    args["view"] = json!("free");
                }
                _ => {}
            }
            assert_eq!(prepared(name, args)["restore"], true);
        }
    }

    #[test]
    fn test_time_scale_tool_reads_sets_and_refuses() {
        let (_tmp, rig) = rig("mcp-time-scale");
        rig.hook.always(json!({"time_scale": 1}));
        for arguments in [
            json!({"profile": "client"}),
            json!({"profile": "client", "factor": null}),
        ] {
            let result = dispatch(
                &rig.control,
                "dcs_time_scale",
                &prepared("dcs_time_scale", arguments),
            )
            .expect("read");
            assert_eq!(result["result"], json!({"time_scale": 1}));
            let last = rig.hook.calls().last().cloned().expect("a call");
            assert_eq!(last.cmd, "time.get");
            assert_eq!(last.args, None);
        }
        for (factor, sent) in [(json!(4), 4.0), (json!(0.25), 0.25), (json!(1), 1.0)] {
            dispatch(
                &rig.control,
                "dcs_time_scale",
                &prepared(
                    "dcs_time_scale",
                    json!({"profile": "client", "factor": factor}),
                ),
            )
            .expect("set");
            let last = rig.hook.calls().last().cloned().expect("a call");
            assert_eq!(last.cmd, "time.set");
            assert_eq!(last.args, Some(json!({"factor": sent})));
            assert_eq!(last.timeout, Duration::from_secs(30));
        }
        let before = rig.hook.calls().len();
        for arguments in [
            json!({}),
            json!({"profile": "client", "factor": 0}),
            json!({"profile": "client", "factor": -2}),
        ] {
            assert!(
                dispatch(
                    &rig.control,
                    "dcs_time_scale",
                    &prepared("dcs_time_scale", arguments.clone())
                )
                .is_err(),
                "{arguments}"
            );
        }
        assert_eq!(rig.hook.calls().len(), before, "refusals send nothing");
        assert_eq!(
            rejects("dcs_time_scale", json!({"factor": "fast"})),
            ["factor"]
        );
        let tool = tools()
            .into_iter()
            .find(|t| t.name == "dcs_time_scale")
            .expect("the tool");
        let compact = compact_tool(&serde_json::to_value(&tool).expect("a tool serializes"));
        let factor = &compact["inputSchema"]["properties"]["factor"];
        assert_eq!(factor["type"], json!("number"), "the nullable factor folds");
        assert!(factor.get("anyOf").is_none() && factor.get("title").is_none());
        let hints = tool.annotations.as_ref().expect("annotations");
        assert_eq!(hints.read_only_hint, Some(false));
        assert_eq!(hints.destructive_hint, Some(false));
        assert_eq!(hints.idempotent_hint, Some(true));
        assert_eq!(hints.open_world_hint, Some(false));
    }

    /// The polling harness tools forward their first request as given, read at
    /// the hook seam; the polls themselves are `control`'s own tests.
    #[test]
    fn test_poll_tools_forward_their_first_request() {
        let (_tmp, rig) = rig("mcp-poll-forward");
        rig.hook.always(json!({"verified": true}));
        // A short timeout ends the poll, so the call returns in time.
        let join = prepared(
            "dcs_client_join",
            json!({"profile": "client", "host": "localhost", "port": 7000,
                   "password": "pw", "timeout": 0.05}),
        );
        let error = dispatch(&rig.control, "dcs_client_join", &join)
            .expect_err("a join that cannot confirm");
        assert!(!error.is_empty());
        let first = rig.hook.calls().first().cloned().expect("the join call");
        let join_calls = rig.hook.calls().len();
        assert_eq!(first.cmd, "client.join");
        let args = first.args.expect("join args");
        assert_eq!(args["host"], json!("localhost"));
        assert_eq!(args["port"], json!(7000));
        assert_eq!(args["password"], json!("pw"));

        let leave = prepared(
            "dcs_client_leave",
            json!({"profile": "client", "timeout": 0.05}),
        );
        let error = dispatch(&rig.control, "dcs_client_leave", &leave)
            .expect_err("a leave that cannot confirm");
        assert!(!error.is_empty());
        let leave_cmds: Vec<String> = rig.hook.calls()[join_calls..]
            .iter()
            .map(|call| call.cmd.clone())
            .collect();
        assert_eq!(leave_cmds.first().expect("the first leave poll"), "status");

        let start = prepared(
            "dcs_start_mission",
            json!({"profile": "client", "timeout": 0.05, "role_row": 3}),
        );
        let error = dispatch(&rig.control, "dcs_start_mission", &start)
            .expect_err("a start that cannot confirm");
        assert!(!error.is_empty());
        // The flow polls before selecting a role, so the requests it made all
        // carry the timeout the call asked for.
        let start_calls: Vec<crate::control::tests::HookCall> =
            rig.hook.calls()[join_calls + 1..].to_vec();
        assert_eq!(
            start_calls.first().expect("the first start poll").cmd,
            "status"
        );
        assert!(
            start_calls
                .iter()
                .all(|call| call.timeout <= Duration::from_millis(60)),
            "the 0.05 s timeout did not reach the polls: {:?}",
            start_calls
                .iter()
                .map(|call| call.timeout)
                .collect::<Vec<Duration>>()
        );
    }

    /// Python's `test_mission_tools_forward_structured_arguments`, read at the
    /// settings file the offline mission tools edit: the value of each `index`
    /// and `path`, and the order of the list operations.
    #[test]
    fn test_mission_tools_forward_their_arguments() {
        let (tmp, rig) = rig("mcp-mission-forward");
        let dir = tmp.0.clone();
        let settings = dir
            .join("DCS.Test")
            .join("Config")
            .join("serverSettings.lua");
        let listed = dispatch(
            &rig.control,
            "dcs_mission_list",
            &prepared("dcs_mission_list", json!({"profile": "server"})),
        )
        .expect("list");
        assert_eq!(
            listed["result"]["missionList"],
            json!(["C:\\missions\\one.miz", "C:\\missions\\two.miz"])
        );
        assert_eq!(listed["profile"], "server");

        dispatch(
            &rig.control,
            "dcs_mission_list_add",
            &prepared(
                "dcs_mission_list_add",
                json!({"profile": "server", "path": "C:\\missions\\three.miz"}),
            ),
        )
        .expect("add");
        let text = fs::read_to_string(&settings).expect("settings");
        assert!(text.contains("three.miz"), "{text}");

        dispatch(
            &rig.control,
            "dcs_mission_remove",
            &prepared(
                "dcs_mission_remove",
                json!({"profile": "server", "index": 2}),
            ),
        )
        .expect("remove");
        let text = fs::read_to_string(&settings).expect("settings");
        assert!(!text.contains("two.miz"), "{text}");

        dispatch(
            &rig.control,
            "dcs_mission_list_restore",
            &prepared("dcs_mission_list_restore", json!({"profile": "server"})),
        )
        .expect("restore");
        let text = fs::read_to_string(&settings).expect("settings");
        assert!(text.contains("two.miz"), "{text}");
        assert!(!text.contains("three.miz"), "{text}");
        // Nothing reached the process host: every call ran offline.
        assert!(rig.host.spawns.borrow().is_empty());
        assert!(rig.hook.calls().is_empty());
    }

    /// The file, capture and log part of Python's
    /// `test_harness_tools_forward_structured_arguments`.
    #[test]
    fn test_harness_tools_forward_their_arguments() {
        let (tmp, rig) = rig("mcp-harness-forward");
        let dir = tmp.0.clone();
        let source = slashes(&dir.join("src").join("test.lua"));
        let installed = dir
            .join("DCS.Test")
            .join("Scripts")
            .join("Hooks")
            .join("test.lua");
        dispatch(
            &rig.control,
            "dcs_hooks_install",
            &prepared(
                "dcs_hooks_install",
                json!({"profile": "server", "files": {"Scripts/Hooks/test.lua": source}}),
            ),
        )
        .expect("install");
        assert!(installed.is_file(), "the hook file was not installed");
        dispatch(
            &rig.control,
            "dcs_hooks_restore",
            &prepared("dcs_hooks_restore", json!({"profile": "server"})),
        )
        .expect("restore");
        assert!(!installed.is_file(), "the hook file was not restored");

        // The log tail: the pattern, the context window, and an explicit file.
        let waited = dispatch(
            &rig.control,
            "dcs_wait_log",
            &prepared(
                "dcs_wait_log",
                json!({"profile": "server", "pattern": "ready", "timeout": 1, "context": 1}),
            ),
        )
        .expect("wait_log");
        assert_eq!(waited["result"]["matched"], json!(true));
        assert!(waited["result"]["match"]
            .as_str()
            .expect("a match")
            .contains("server ready"));
        assert_eq!(
            dispatch(
                &rig.control,
                "dcs_wait_log",
                &prepared(
                    "dcs_wait_log",
                    json!({"profile": "server", "pattern": "never", "timeout": 0.1}),
                ),
            )
            .expect("a timed-out wait")["result"]["matched"],
            json!(false)
        );
    }

    /// The capture seam of `dcs_screenshot`: the path and focus as given, and
    /// the running process the client is found by.
    #[test]
    fn test_screenshot_forwards_path_and_focus() {
        let (tmp, rig) = rig_running("mcp-screenshot", 3);
        let dir = tmp.0.clone();
        let paths: Vec<std::path::PathBuf> = [false, true]
            .iter()
            .map(|focus| dir.join(format!("shot-{focus}.png")))
            .collect();
        for (path, focus) in paths.iter().zip([false, true]) {
            dispatch(
                &rig.control,
                "dcs_screenshot",
                &prepared(
                    "dcs_screenshot",
                    json!({"profile": "server", "path": path, "focus": focus, "method": "desktop"}),
                ),
            )
            .unwrap_or_else(|error| panic!("screenshot focus {focus}: {error}"));
        }
        let seen: Vec<std::ffi::OsString> = paths
            .iter()
            .map(|path| path.as_os_str().to_os_string())
            .collect();
        assert_eq!(rig.capture.paths(), seen);
        assert_eq!(rig.capture.focus(), vec![false, true]);
    }

    /// The coerced value is what reaches `control`: an `int` from `"2"` selects
    /// mission 2, and `dcs_force_slot` keeps a JSON player id a string.
    #[test]
    fn test_coercion_reaches_control() {
        let (tmp, rig) = rig("mcp-coercion");
        let dir = tmp.0.clone();
        let settings = dir
            .join("DCS.Test")
            .join("Config")
            .join("serverSettings.lua");
        rig.hook.always(json!({"verified": true}));
        dispatch(
            &rig.control,
            "dcs_mission_list_remove",
            &prepared(
                "dcs_mission_list_remove",
                json!({"profile": "server", "index": "2"}),
            ),
        )
        .expect("remove mission 2 from a string");
        let text = fs::read_to_string(&settings).expect("settings");
        assert!(
            !text.contains("two.miz"),
            "index \"2\" removed the wrong entry: {text}"
        );
        assert!(text.contains("one.miz"), "{text}");

        dispatch(
            &rig.control,
            "dcs_force_slot",
            &prepared(
                "dcs_force_slot",
                json!({"profile": "server", "player": "2", "slot": "101_2", "side": 1}),
            ),
        )
        .expect("force slot for a string player");
        let last = rig.hook.calls().last().cloned().expect("the force call");
        let args = last.args.expect("force args");
        assert_eq!(args["player"], json!("2"));
        assert_eq!(args["side"], json!(1));
    }

    /// `dcs_scenario` forwards the steps and the summary path, and returns the
    /// run result as is (no `profile` wrapper).
    #[test]
    fn test_scenario_forwards_steps_and_path() {
        let (tmp, rig) = rig("mcp-scenario");
        let dir = tmp.0.clone();
        let summary = dir.join("out").join("summary.json");
        let run = dispatch(
            &rig.control,
            "dcs_scenario",
            &prepared(
                "dcs_scenario",
                json!({"steps": [{"operation": "status"}], "path": summary}),
            ),
        )
        .expect("a status step");
        assert_eq!(run["success"], json!(true));
        assert_eq!(run["steps"][0]["profile"], json!("server"));
        assert_eq!(run["steps"][0]["operation"], json!("status"));
        assert!(summary.is_file(), "the summary was not written");
        assert!(fs::read_to_string(&summary)
            .expect("summary")
            .contains("\"success\""));
        let error = dispatch(
            &rig.control,
            "dcs_scenario",
            &prepared("dcs_scenario", json!({"steps": [], "path": summary})),
        )
        .expect_err("an empty step list");
        assert_eq!(error, "scenario requires 1..100 steps");
    }

    /// Two calls in flight run one after the other, because every call takes
    /// Python's lock. Holding the lock here proves the second call waits.
    #[test]
    fn test_two_calls_in_flight_run_one_after_the_other() {
        let (_tmp, config) = config("mcp-serialize");
        let shared = Arc::new(Shared {
            config: Arc::new(config),
            tools: tools(),
            compact_tools: Vec::new(),
            lock: Mutex::new(()),
        });
        let arguments = Map::new();
        let guard = shared.lock.lock().expect("the host lock");
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = Arc::clone(&shared);
        std::thread::spawn(move || {
            let result = invoke(&worker, "dcs_profiles", &arguments);
            let _ = sender.send(result.structured_content.is_some());
        });
        assert!(
            receiver.recv_timeout(Duration::from_millis(200)).is_err(),
            "a call ran while another held the host lock"
        );
        drop(guard);
        assert!(
            receiver
                .recv_timeout(Duration::from_secs(10))
                .expect("the call finished"),
            "dcs_profiles failed"
        );
        // An unknown tool is an error result, never a JSON-RPC error.
        let result = invoke(&shared, "dcs_nope", &Map::new());
        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            result.content[0].as_text().expect("a text block").text,
            "Unknown tool: dcs_nope"
        );
    }

    /// Python's `test_startup_config_failure_has_stderr_only`.
    #[test]
    fn test_startup_config_failure_is_stderr_only() {
        let tmp = temp_dir("mcp-config-failure");
        let missing = tmp.0.join("missing.toml").display().to_string();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(&["-c".to_string(), missing], &mut out, &mut err);
        assert_eq!(code, 1);
        assert!(out.is_empty(), "stdout: {}", String::from_utf8_lossy(&out));
        let text = String::from_utf8(err).expect("utf-8 stderr");
        assert!(text.contains("config file not found"), "{text}");
        assert!(text.starts_with("dcsctl-mcp: "), "{text}");
    }

    /// Python's `test_installed_entry_point_help`, and the usage errors: exit
    /// 2, the usage line and `dcsctl-mcp: error: ...` on standard error.
    #[test]
    fn test_help_text_and_usage_errors() {
        for flag in ["--help", "-h"] {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            assert_eq!(run(&[flag.to_string()], &mut out, &mut err), 0, "{flag}");
            let text = String::from_utf8(out).expect("utf-8 stdout");
            assert_eq!(text, HELP, "{flag}");
            assert!(text.contains("stdio MCP server"), "{flag}");
            assert!(String::from_utf8_lossy(&err).is_empty(), "{flag}");
        }
        for (argv, message) in [
            (
                vec!["--bogus".to_string()],
                "unrecognized arguments: --bogus",
            ),
            (
                vec!["-c".to_string()],
                "argument -c/--config: expected one argument",
            ),
            (
                vec!["--help=x".to_string()],
                "argument -h/--help: ignored explicit argument 'x'",
            ),
        ] {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            assert_eq!(run(&argv, &mut out, &mut err), 2, "{argv:?}");
            assert!(out.is_empty(), "{argv:?} stdout");
            let text = String::from_utf8(err).expect("utf-8 stderr");
            assert!(
                text.starts_with("usage: dcsctl-mcp [-h] [-c CONFIG]"),
                "{argv:?}: {text}"
            );
            assert!(
                text.contains(&format!("dcsctl-mcp: error: {message}")),
                "{argv:?}: {text}"
            );
        }
    }

    #[test]
    fn test_mcp_events_and_wait_dispatch() {
        let (_tmp, rig) = rig("mcp-events-wait");
        rig.hook
            .reply(Ok(json!({ "seq": 4, "boot_id": "b1", "events": [] })));
        rig.hook.reply(Ok(json!({
            "matched": { "seq": 5, "name": "sim_start" },
            "seq": 5,
            "boot_id": "b1"
        })));
        let ev = dispatch(
            &rig.control,
            "dcs_events",
            json!({ "after_seq": 3 }).as_object().unwrap(),
        )
        .expect("dcs_events");
        assert_eq!(ev["result"]["seq"], json!(4));
        let w = dispatch(
            &rig.control,
            "dcs_wait",
            json!({ "until": ["sim_start"], "after_seq": 4, "timeout": 15.0 })
                .as_object()
                .unwrap(),
        )
        .expect("dcs_wait");
        assert_eq!(w["result"]["matched"]["name"], json!("sim_start"));
        let calls = rig.hook.calls();
        assert_eq!(calls[0].cmd, "events");
        assert_eq!(calls[1].cmd, "wait");
    }

    #[test]
    fn test_mcp_record_tools_in_catalog() {
        let (_tmp, rig) = rig("mcp-record-catalog");
        let server = McpServer::new(rig.control.config.clone());
        let names: Vec<&str> = server
            .shared
            .tools
            .iter()
            .map(|t| t.name.as_ref())
            .collect();
        assert!(names.contains(&"dcs_record_start"));
        assert!(names.contains(&"dcs_record_stop"));
        assert!(names.contains(&"dcs_record"));
    }
}
