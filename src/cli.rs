//! dcsctl command-line interface (Rust port of `dcsctl/cli.py`).
//!
//! Execution context: the whole front end of the `dcsctl` binary. [`main`]
//! reads the real arguments (`std::env::args_os`, converted lossily) and
//! [`run`] parses them, loads `config.toml`, resolves the profile and
//! dispatches to the `control` layer. The argument parser here is
//! hand-written: Python 3.11's `argparse` behaviour is the specification, so
//! abbreviated long options, `--opt=value`, negative-number values, subparser
//! remainder capture, per-parser help and usage text, the
//! `unrecognized arguments` propagation, and exit codes 0/1/2 all live in
//! this module. Help and usage text are the constants below, captured from
//! Python at `COLUMNS=80` and printed at any terminal width.
//!
//! Side effects: writes to the two streams it is given. Files, processes and
//! the in-DCS hook are touched only through `control` and `hookinstall`;
//! nothing in this module starts DCS on its own.
//!
//! Differences from Python, all accepted by the port brief: `\n` written to
//! either stream becomes `\r\n`, as Python's text-mode streams do; a
//! malformed scenario spec reports `serde_json`'s text and refuses `NaN`,
//! `Infinity` and integers past 64 bits (Python reports its decoder's text and
//! accepts them); OS failures carry this crate's text, not Python's
//! `[Errno N]` form; an `int` past `i128` is refused where Python's
//! unbounded `int()` accepts it; `force-slot` treats only ASCII digits as an
//! ID (Python's `str.isdecimal()` also accepts non-ASCII decimal digits);
//! `int`/`float` parse ASCII text (Python accepts non-ASCII digits and
//! whitespace there). Where Python raises an exception that no `except`
//! catches and dies with a traceback - an invalid `wait-log` regex, a
//! `hook uninstall` write that fails, a `wait-log`/`scenario` `ControlError` -
//! this prints the same one-line `dcsctl: <text>` form with exit 1.
//!
//! `call` - one raw hook request, printed as the hook answered - is Rust-only:
//! frozen Python has no raw hook call command, so no golden records its text
//! and its `--params` / `--timeout` checks are this port's own.

use std::fs;
use std::io::Write;
use std::ops::ControlFlow;
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::client::{self, PROBE_TIMEOUT};
use crate::config::{Config, Profile};
use crate::control::{CameraArgs, ControlError, DcsControl, DEFAULT_TIMEOUT};
use crate::hookinstall;
use crate::pyfmt;
use crate::record;
use crate::scenario;
use crate::trial;

/// Help text for `dcsctl`, exactly as Python prints it at COLUMNS=80.
const HELP_ROOT: &str = "usage: dcsctl [-h] [--version] [-p PROFILE] [-c CONFIG] [--json]\n              [--timeout TIMEOUT]\n              {status,wait-log,hooks,client-join,client-leave,scenario,force-slot,start-mission,screenshot,camera,time-scale,ps,start,stop,restart,kill,pause,unpause,players,kick,chat,mission,hook,profiles,call,trial}\n              ...\n\nControl DCS clients and dedicated servers from the command line.\n\npositional arguments:\n  {status,wait-log,hooks,client-join,client-leave,scenario,force-slot,start-mission,screenshot,camera,time-scale,ps,start,stop,restart,kill,pause,unpause,players,kick,chat,mission,hook,profiles,call,trial}\n    status              process + live status\n    wait-log            wait for a regex in a profile log\n    hooks               reversible test hook installation\n    client-join         join MP and wait for a loaded client mission\n    client-leave        disconnect client and wait until ready to join again\n    scenario            run JSON steps with automatic stop/restore\n    force-slot          server: move player name/ID to a slot ID\n    start-mission       client: FLY, unpause, wait for model time\n    screenshot          capture the selected foreground DCS window to PNG\n    camera              client: set/hold, read or release the F11 camera\n    time-scale          client: read, set or reset the single-player time multiplier\n    ps                  list all running DCS clients and servers\n    start               cold-start the selected profile\n    stop                graceful shutdown (fallback kill)\n    restart             stop then start\n    kill                force-kill the server process\n    pause               pause the running mission\n    unpause             unpause the running mission\n    players             list connected players\n    kick                kick a player by id\n    chat                broadcast a chat message\n    mission             mission list / load / manage\n    hook                install / manage the in-DCS hook\n    profiles            list configured profiles\n    call                send one raw hook request and print its result\n    trial               run Lua steps against a mission\n\noptions:\n  -h, --help            show this help message and exit\n  --version             show program's version number and exit\n  -p PROFILE, --profile PROFILE\n                        profile name (default from config)\n  -c CONFIG, --config CONFIG\n                        path to config.toml\n  --json                raw JSON output\n  --timeout TIMEOUT     seconds to wait for graceful stop/restart\n";

/// Help text for `dcsctl status`, exactly as Python prints it at COLUMNS=80.
const HELP_STATUS: &str =
    "usage: dcsctl status [-h]\n\noptions:\n  -h, --help  show this help message and exit\n";

/// Help text for `dcsctl wait-log`, exactly as Python prints it at COLUMNS=80.
const HELP_WAIT_LOG: &str = "usage: dcsctl wait-log [-h] [--file FILE] [--context CONTEXT] [--from-end]\n                       [--timeout TIMEOUT]\n                       pattern\n\npositional arguments:\n  pattern\n\noptions:\n  -h, --help         show this help message and exit\n  --file FILE\n  --context CONTEXT\n  --from-end         only search newly appended bytes\n  --timeout TIMEOUT\n";

/// Help text for `dcsctl events`.
const HELP_EVENTS: &str = "usage: dcsctl events [-h] [--after-seq N]\n\noptions:\n  -h, --help      show this help message and exit\n  --after-seq N   only return events with seq > N\n";

/// Help text for `dcsctl wait`.
const HELP_WAIT: &str = "usage: dcsctl wait [-h] [--after-seq N] [--timeout S] EVENT [EVENT ...]\n\npositional arguments:\n  EVENT           hook event name(s) to wait for\n\noptions:\n  -h, --help      show this help message and exit\n  --after-seq N   only match events with seq > N\n  --timeout S     seconds to wait (0 < S <= 600)\n";

/// Help text for `dcsctl hooks`, exactly as Python prints it at COLUMNS=80.
const HELP_HOOKS: &str = "usage: dcsctl hooks [-h] {install,restore} ...\n\npositional arguments:\n  {install,restore}\n\noptions:\n  -h, --help         show this help message and exit\n";

/// Help text for `dcsctl hooks install`, exactly as Python prints it at COLUMNS=80.
const HELP_HOOKS_INSTALL: &str = "usage: dcsctl hooks install [-h] files [files ...]\n\npositional arguments:\n  files       Scripts/Hooks/NAME=SOURCE or Config/autoexec.cfg=SOURCE\n\noptions:\n  -h, --help  show this help message and exit\n";

/// Help text for `dcsctl hooks restore`, exactly as Python prints it at COLUMNS=80.
const HELP_HOOKS_RESTORE: &str =
    "usage: dcsctl hooks restore [-h]\n\noptions:\n  -h, --help  show this help message and exit\n";

/// Help text for `dcsctl client-join`, exactly as Python prints it at COLUMNS=80.
const HELP_CLIENT_JOIN: &str = "usage: dcsctl client-join [-h] [--port PORT] [--password PASSWORD]\n                          [--timeout TIMEOUT]\n                          host\n\npositional arguments:\n  host\n\noptions:\n  -h, --help           show this help message and exit\n  --port PORT\n  --password PASSWORD\n  --timeout TIMEOUT\n";

/// Help text for `dcsctl client-leave`, exactly as Python prints it at COLUMNS=80.
const HELP_CLIENT_LEAVE: &str = "usage: dcsctl client-leave [-h] [--timeout TIMEOUT]\n\noptions:\n  -h, --help         show this help message and exit\n  --timeout TIMEOUT\n";

/// Help text for `dcsctl scenario`, exactly as Python prints it at COLUMNS=80.
const HELP_SCENARIO: &str = "usage: dcsctl scenario [-h] --summary SUMMARY spec\n\npositional arguments:\n  spec               JSON file containing profile/operation/args steps\n\noptions:\n  -h, --help         show this help message and exit\n  --summary SUMMARY  new summary.json output path\n";

/// Help text for `dcsctl force-slot`, exactly as Python prints it at COLUMNS=80.
const HELP_FORCE_SLOT: &str = "usage: dcsctl force-slot [-h] [--side {0,1,2}] player slot\n\npositional arguments:\n  player\n  slot            slot ID; empty string for spectators\n\noptions:\n  -h, --help      show this help message and exit\n  --side {0,1,2}\n";

/// Help text for `dcsctl start-mission`, exactly as Python prints it at COLUMNS=80.
const HELP_START_MISSION: &str = "usage: dcsctl start-mission [-h] [--timeout TIMEOUT] [--role-row ROLE_ROW]\n\noptions:\n  -h, --help           show this help message and exit\n  --timeout TIMEOUT\n  --role-row ROLE_ROW  zero-based SP role dialog row (default 0)\n";

/// Help text for `dcsctl screenshot`.
const HELP_SCREENSHOT: &str = "usage: dcsctl screenshot [-h] [--focus] [--method {wgc,desktop}] [--restore] path\n\npositional arguments:\n  path\n\noptions:\n  -h, --help            show this help message and exit\n  --focus               bring the selected window forward before capture\n  --method {wgc,desktop}\n                        capture backend (default wgc)\n  --restore             restore a minimized window without focusing before capture\n";

/// Help text for `dcsctl record`.
const HELP_RECORD: &str = "usage: dcsctl record [-h] {start,stop} ... | output (--seconds N | --until EVENT)\n\npositional arguments:\n  {start,stop}          recording subcommands\n  output                output .mp4 path (when using --seconds or --until)\n\noptions:\n  -h, --help            show this help message and exit\n  --seconds N           record for N seconds\n  --until EVENT         record until hook event fires (repeatable)\n  --timeout S           wait timeout in seconds for --until (default 45)\n  --fps N               frame rate 1..60 (default 30)\n  --max-seconds N       worker safety cap 1..3600 (default 600)\n  --restore             restore a minimized window without focusing\n";

/// Help text for `dcsctl record start`.
const HELP_RECORD_START: &str = "usage: dcsctl record start [-h] [--fps N] [--max-seconds N] [--restore] output\n\npositional arguments:\n  output                output .mp4 path\n\noptions:\n  -h, --help            show this help message and exit\n  --fps N               frame rate 1..60 (default 30)\n  --max-seconds N       worker safety cap 1..3600 (default 600)\n  --restore             restore a minimized window without focusing\n";

/// Help text for `dcsctl record stop`.
const HELP_RECORD_STOP: &str = "usage: dcsctl record stop [-h] [id]\n\npositional arguments:\n  id                    optional recording id\n\noptions:\n  -h, --help            show this help message and exit\n";

/// Help text for `dcsctl camera`, exactly as Python prints it at COLUMNS=80.
const HELP_CAMERA: &str = "usage: dcsctl camera [-h] {set,get,release,view,move} ...\n\npositional arguments:\n  {set,get,release,view,move}\n    set                 hold an exact pose in DCS world metres\n    get                 read current pose and hold state\n    release             release hold and reset zoom when running\n    view                switch to a named DCS view (optionally on a unit)\n    move                move camera relative to its current pose\n\noptions:\n  -h, --help            show this help message and exit\n";

/// Help text for `dcsctl camera set`, exactly as Python prints it at COLUMNS=80.
const HELP_CAMERA_SET: &str = "usage: dcsctl camera set [-h] --pos X Y Z (--target X Y Z | --forward X Y Z)\n                         [--zoom-steps ZOOM_STEPS]\n\noptions:\n  -h, --help            show this help message and exit\n  --pos X Y Z\n  --target X Y Z\n  --forward X Y Z\n  --zoom-steps ZOOM_STEPS\n                        external zoom steps 0..100; requires unpaused mission\n";

/// Help text for `dcsctl camera get`, exactly as Python prints it at COLUMNS=80.
const HELP_CAMERA_GET: &str =
    "usage: dcsctl camera get [-h]\n\noptions:\n  -h, --help  show this help message and exit\n";

/// Help text for `dcsctl camera release`, exactly as Python prints it at COLUMNS=80.
const HELP_CAMERA_RELEASE: &str = "usage: dcsctl camera release [-h]\n\noptions:\n  -h, --help  show this help message and exit\n";

/// Help text for `dcsctl camera view`.
const HELP_CAMERA_VIEW: &str = "usage: dcsctl camera view [-h] [--unit UNIT] name\n\npositional arguments:\n  name         view name (cockpit, external, external-me, flyby, flyby-jump,\n               rear, chase, chase-arcade, fight, fight-ground, ground, ship,\n               lso, map, free, free-jump, static, weapon, weapon-target,\n               traffic)\n\noptions:\n  -h, --help   show this help message and exit\n  --unit UNIT  target unit name (external, ground, ship, static)\n";

/// Help text for `dcsctl camera move`.
const HELP_CAMERA_MOVE: &str = "usage: dcsctl camera move [-h] [--yaw DEG] [--pitch DEG] [--zoom STEPS]\n                          [--distance M]\n\noptions:\n  -h, --help    show this help message and exit\n  --yaw DEG     orbit right (+) in unit views; look right (+) in F11/cockpit\n  --pitch DEG   orbit up (+) in unit views; look up (+) in F11/cockpit\n  --zoom STEPS  signed zoom steps (-100..100); FOV is not read back\n  --distance M  relative distance in metres (+ away/backward; F11 or unit views)\n";

/// Help text for `dcsctl time-scale`.
const HELP_TIME_SCALE: &str = "usage: dcsctl time-scale [-h] {get,set,reset} ...\n\npositional arguments:\n  {get,set,reset}\n    get                 read the single-player time multiplier\n    set                 set the single-player time multiplier\n    reset               reset the single-player time multiplier to 1x\n\noptions:\n  -h, --help            show this help message and exit\n";

/// Help text for `dcsctl time-scale get`.
const HELP_TIME_SCALE_GET: &str =
    "usage: dcsctl time-scale get [-h]\n\noptions:\n  -h, --help  show this help message and exit\n";

/// Help text for `dcsctl time-scale set`.
const HELP_TIME_SCALE_SET: &str = "usage: dcsctl time-scale set [-h] factor\n\npositional arguments:\n  factor      multiplier: 0.015625..0.5 (halving), 1, 2-20 (step 1), 30-100\n              (step 10), 200-1000 (step 100); needs an unpaused SP mission\n\noptions:\n  -h, --help  show this help message and exit\n";

/// Help text for `dcsctl time-scale reset`.
const HELP_TIME_SCALE_RESET: &str =
    "usage: dcsctl time-scale reset [-h]\n\noptions:\n  -h, --help  show this help message and exit\n";

/// Help text for `dcsctl ps`, exactly as Python prints it at COLUMNS=80.
const HELP_PS: &str =
    "usage: dcsctl ps [-h]\n\noptions:\n  -h, --help  show this help message and exit\n";

/// Help text for `dcsctl start`, exactly as Python prints it at COLUMNS=80.
const HELP_START: &str =
    "usage: dcsctl start [-h]\n\noptions:\n  -h, --help  show this help message and exit\n";

/// Help text for `dcsctl stop`, exactly as Python prints it at COLUMNS=80.
const HELP_STOP: &str = "usage: dcsctl stop [-h] [--force]\n\noptions:\n  -h, --help  show this help message and exit\n  --force     skip graceful, kill immediately\n";

/// Help text for `dcsctl restart`, exactly as Python prints it at COLUMNS=80.
const HELP_RESTART: &str = "usage: dcsctl restart [-h] [--force]\n\noptions:\n  -h, --help  show this help message and exit\n  --force     skip graceful stop\n";

/// Help text for `dcsctl kill`, exactly as Python prints it at COLUMNS=80.
const HELP_KILL: &str =
    "usage: dcsctl kill [-h]\n\noptions:\n  -h, --help  show this help message and exit\n";

/// Help text for `dcsctl pause`, exactly as Python prints it at COLUMNS=80.
const HELP_PAUSE: &str =
    "usage: dcsctl pause [-h]\n\noptions:\n  -h, --help  show this help message and exit\n";

/// Help text for `dcsctl unpause`, exactly as Python prints it at COLUMNS=80.
const HELP_UNPAUSE: &str =
    "usage: dcsctl unpause [-h]\n\noptions:\n  -h, --help  show this help message and exit\n";

/// Help text for `dcsctl players`, exactly as Python prints it at COLUMNS=80.
const HELP_PLAYERS: &str =
    "usage: dcsctl players [-h]\n\noptions:\n  -h, --help  show this help message and exit\n";

/// Help text for `dcsctl kick`, exactly as Python prints it at COLUMNS=80.
const HELP_KICK: &str = "usage: dcsctl kick [-h] [--message MESSAGE] id\n\npositional arguments:\n  id\n\noptions:\n  -h, --help            show this help message and exit\n  --message MESSAGE, -m MESSAGE\n";

/// Help text for `dcsctl chat`, exactly as Python prints it at COLUMNS=80.
const HELP_CHAT: &str = "usage: dcsctl chat [-h] message\n\npositional arguments:\n  message\n\noptions:\n  -h, --help  show this help message and exit\n";

/// Help text for `dcsctl mission`, exactly as Python prints it at COLUMNS=80.
const HELP_MISSION: &str = "usage: dcsctl mission [-h] {list,next,stop,restore,load,add,run,rm} ...\n\npositional arguments:\n  {list,next,stop,restore,load,add,run,rm}\n    list                show the mission list\n    next                load the next mission in the list\n    stop                stop the current mission\n    restore             restore settings after temporary list edits\n    load                load a mission by path\n    add                 append a mission to the list\n    run                 run mission list entry N\n    rm                  delete mission list entry N\n\noptions:\n  -h, --help            show this help message and exit\n";

/// Help text for `dcsctl mission list`, exactly as Python prints it at COLUMNS=80.
const HELP_MISSION_LIST: &str =
    "usage: dcsctl mission list [-h]\n\noptions:\n  -h, --help  show this help message and exit\n";

/// Help text for `dcsctl mission next`, exactly as Python prints it at COLUMNS=80.
const HELP_MISSION_NEXT: &str =
    "usage: dcsctl mission next [-h]\n\noptions:\n  -h, --help  show this help message and exit\n";

/// Help text for `dcsctl mission stop`, exactly as Python prints it at COLUMNS=80.
const HELP_MISSION_STOP: &str =
    "usage: dcsctl mission stop [-h]\n\noptions:\n  -h, --help  show this help message and exit\n";

/// Help text for `dcsctl mission restore`, exactly as Python prints it at COLUMNS=80.
const HELP_MISSION_RESTORE: &str = "usage: dcsctl mission restore [-h]\n\noptions:\n  -h, --help  show this help message and exit\n";

/// Help text for `dcsctl mission load`, exactly as Python prints it at COLUMNS=80.
const HELP_MISSION_LOAD: &str = "usage: dcsctl mission load [-h] [--restart] path\n\npositional arguments:\n  path\n\noptions:\n  -h, --help  show this help message and exit\n  --restart   stop the client and relaunch with --mission\n";

/// Help text for `dcsctl mission add`, exactly as Python prints it at COLUMNS=80.
const HELP_MISSION_ADD: &str = "usage: dcsctl mission add [-h] [--temporary] path\n\npositional arguments:\n  path\n\noptions:\n  -h, --help   show this help message and exit\n  --temporary  snapshot settings for mission restore; profile must be stopped\n";

/// Help text for `dcsctl mission run`, exactly as Python prints it at COLUMNS=80.
const HELP_MISSION_RUN: &str = "usage: dcsctl mission run [-h] index\n\npositional arguments:\n  index\n\noptions:\n  -h, --help  show this help message and exit\n";

/// Help text for `dcsctl mission rm`, exactly as Python prints it at COLUMNS=80.
const HELP_MISSION_RM: &str = "usage: dcsctl mission rm [-h] [--temporary] index\n\npositional arguments:\n  index\n\noptions:\n  -h, --help   show this help message and exit\n  --temporary  snapshot settings for mission restore; profile must be stopped\n";

/// Help text for `dcsctl hook`, exactly as Python prints it at COLUMNS=80.
const HELP_HOOK: &str = "usage: dcsctl hook [-h] {install,uninstall,ping} ...\n\npositional arguments:\n  {install,uninstall,ping}\n    install             copy the hook + config into the profile\n    uninstall           remove the hook + config\n    ping                check the hook is answering\n\noptions:\n  -h, --help            show this help message and exit\n";

/// Help text for `dcsctl hook install`, exactly as Python prints it at COLUMNS=80.
const HELP_HOOK_INSTALL: &str =
    "usage: dcsctl hook install [-h]\n\noptions:\n  -h, --help  show this help message and exit\n";

/// Help text for `dcsctl hook uninstall`, exactly as Python prints it at COLUMNS=80.
const HELP_HOOK_UNINSTALL: &str = "usage: dcsctl hook uninstall [-h]\n\noptions:\n  -h, --help  show this help message and exit\n";

/// Help text for `dcsctl hook ping`, exactly as Python prints it at COLUMNS=80.
const HELP_HOOK_PING: &str =
    "usage: dcsctl hook ping [-h]\n\noptions:\n  -h, --help  show this help message and exit\n";

/// Help text for `dcsctl profiles`, exactly as Python prints it at COLUMNS=80.
const HELP_PROFILES: &str =
    "usage: dcsctl profiles [-h]\n\noptions:\n  -h, --help  show this help message and exit\n";

/// Help text for `dcsctl call`, exactly as Python prints it at COLUMNS=80.
const HELP_CALL: &str = "usage: dcsctl call [-h] [--params PARAMS | --params-file PARAMS_FILE]\n                   [--timeout TIMEOUT]\n                   method\n\npositional arguments:\n  method                hook method name, e.g. lua.exec\n\noptions:\n  -h, --help            show this help message and exit\n  --params PARAMS       JSON object sent as the request args\n  --params-file PARAMS_FILE\n                        file holding the JSON object sent as the request args\n  --timeout TIMEOUT     seconds to wait for the reply (default 5)\n";

/// Help text for `dcsctl trial`, in the same argparse shape (a Rust-only
/// command, so there is no Python recording of it).
const HELP_TRIAL: &str = "usage: dcsctl trial [-h] [--script SCRIPT] [--code CODE] [--seconds SECONDS]\n                    [--until-event UNTIL_EVENT] [--until-grace UNTIL_GRACE]\n                    [--keep-going] [--event-pattern EVENT_PATTERN] [--stop]\n                    [--timeout TIMEOUT]\n                    mission\n\npositional arguments:\n  mission               .miz to load unchanged\n\noptions:\n  -h, --help            show this help message and exit\n  --script SCRIPT       Lua file to inject, in command-line order\n  --code CODE           Lua text to inject, in command-line order\n  --seconds SECONDS     model seconds to run (0..3600, default 60)\n  --until-event UNTIL_EVENT\n                        event name to stop after\n  --until-grace UNTIL_GRACE\n                        model seconds after --until-event (default 5)\n  --keep-going          keep running after a script error\n  --event-pattern EVENT_PATTERN\n                        regex of the event lines to collect\n  --stop                stop the server afterwards\n  --timeout TIMEOUT     seconds per process-exit wait (default 45)\n";

/// How one option or positional converts its text: argparse's `type`/`action`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// `action="store_true"`: presence is the value, and it takes no argument.
    Flag,
    /// `action="help"`: prints this parser's help and exits 0.
    Help,
    /// `action="version"`: prints the version and exits 0.
    Version,
    /// No `type`: the text itself is the value.
    Str,
    /// `type=int`.
    Int,
    /// `type=int` with `choices=[0, 1, 2]`.
    Side,
    /// `type=float`.
    Float,
    /// `action="append"` of a path, pushed onto `steps` as `{"file": PATH}`.
    StepFile,
    /// `action="append"` of Lua text, pushed onto `steps` as `{"code": LUA}`.
    StepCode,
    /// `action="append"` of string values (splitting on commas if present).
    AppendStr,
}

/// One option of a parser: Python's option strings in definition order (the
/// `argument <name>: ...` messages join them with `/`), its destination, kind,
/// how many values it takes, and whether it is `required=True`. A subcommand's
/// `--timeout` has no default (`argparse.SUPPRESS`), so the top-level value
/// stays unless the subcommand is given one.
struct Opt {
    names: &'static [&'static str],
    dest: &'static str,
    kind: Kind,
    nargs: usize,
    required: bool,
}

impl Opt {
    /// Every parser's `-h`/`--help`.
    const HELP: Opt = Opt {
        names: &["-h", "--help"],
        dest: "",
        kind: Kind::Help,
        nargs: 0,
        required: false,
    };

    /// The top parser's `--version`.
    const VERSION: Opt = Opt {
        names: &["--version"],
        dest: "",
        kind: Kind::Version,
        nargs: 0,
        required: false,
    };

    /// An option with every flag explicit, so each parser reads like Python's
    /// `add_argument` call.
    const fn new(
        names: &'static [&'static str],
        dest: &'static str,
        kind: Kind,
        nargs: usize,
        required: bool,
    ) -> Opt {
        Opt {
            names,
            dest,
            kind,
            nargs,
            required,
        }
    }

    /// `action="store_true"`.
    const fn flag(names: &'static [&'static str], dest: &'static str) -> Opt {
        Self::new(names, dest, Kind::Flag, 0, false)
    }

    /// A valued option with a default.
    const fn value(names: &'static [&'static str], dest: &'static str, kind: Kind) -> Opt {
        Self::new(names, dest, kind, 1, false)
    }

    /// `default=argparse.SUPPRESS`: only the top parser seeds `--timeout`.
    const fn suppressed(names: &'static [&'static str], dest: &'static str) -> Opt {
        Self::new(names, dest, Kind::Float, 1, false)
    }

    /// `required=True`.
    const fn required(names: &'static [&'static str], dest: &'static str, kind: Kind) -> Opt {
        Self::new(names, dest, kind, 1, true)
    }

    /// `nargs=3`, as `camera set`'s triples.
    const fn triple(names: &'static [&'static str], dest: &'static str, kind: Kind) -> Opt {
        Self::new(names, dest, kind, 3, false)
    }

    /// The name the error messages use: Python's `_get_action_name`, the option
    /// strings joined with `/`.
    fn name(&self) -> String {
        self.names.join("/")
    }
}

/// One positional argument: Python's `dest`, its kind, and `nargs="+"` (the
/// only multi-value positional in this CLI).
struct Pos {
    dest: &'static str,
    kind: Kind,
    many: bool,
}

impl Pos {
    /// A required positional, as argparse's default for `nargs=None`.
    fn one(dest: &'static str, kind: Kind) -> Pos {
        Pos {
            dest,
            kind,
            many: false,
        }
    }

    /// `nargs="+"`.
    fn many(dest: &'static str, kind: Kind) -> Pos {
        Pos {
            dest,
            kind,
            many: true,
        }
    }
}

/// A subcommand: its name and the parser that handles it.
struct Sub {
    name: &'static str,
    parser: Parser,
}

/// One `add_mutually_exclusive_group()`: its two member destinations, and
/// whether the group is `required=True` (`camera set`'s direction) or may be
/// left out entirely (`call`'s params source).
struct Group {
    dests: [&'static str; 2],
    required: bool,
}

/// One parser: its prog (which prefixes its usage and error lines), help text,
/// options, positionals, subcommands and their `dest`, its [`Group`],
/// `allow_abbrev`, and the defaults its actions seed before parsing.
struct Parser {
    prog: &'static str,
    help: &'static str,
    opts: Vec<Opt>,
    pos: Vec<Pos>,
    subs: Vec<Sub>,
    subs_dest: Option<&'static str>,
    group: Option<Group>,
    allow_abbrev: bool,
    defaults: Vec<(&'static str, Value)>,
}

impl Parser {
    /// A parser with only `-h`/`--help`, as Python's `add_parser(name)` gives,
    /// the base every fuller parser is built from with struct update syntax.
    fn bare(prog: &'static str, help: &'static str) -> Parser {
        Parser {
            prog,
            help,
            opts: vec![Opt::HELP],
            pos: Vec::new(),
            subs: Vec::new(),
            subs_dest: None,
            group: None,
            allow_abbrev: true,
            defaults: Vec::new(),
        }
    }

    /// The `usage:` block of this parser: the head of its help text, which
    /// Python's `print_usage` writes on its own line before an error.
    fn usage(&self) -> String {
        match self.help.split_once("\n\n") {
            Some((head, _)) => format!("{head}\n"),
            None => self.help.to_string(),
        }
    }

    /// The subcommand names, as the `invalid choice` message lists them.
    fn choice_names(&self) -> String {
        self.subs
            .iter()
            .map(|sub| pyfmt::repr_str(sub.name))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// `add_parser(name)` in a subcommand list.
fn sub(name: &'static str, parser: Parser) -> Sub {
    Sub { name, parser }
}

/// Add `--restore` to this command and every subcommand, without touching others.
fn with_restore(mut parser: Parser) -> Parser {
    parser.opts.push(Opt::flag(&["--restore"], "restore"));
    parser.help = Box::leak(
        format!(
            "{}  --restore             restore a minimized client without focusing\n",
            parser.help
        )
        .into_boxed_str(),
    );
    parser.subs = parser
        .subs
        .into_iter()
        .map(|sub| Sub {
            name: sub.name,
            parser: with_restore(sub.parser),
        })
        .collect();
    parser
}

/// Python's `build_parser()`: the top parser with all 24 subcommands, in the
/// order the parser defines them.
fn root_parser() -> Parser {
    Parser {
        opts: vec![
            Opt::HELP,
            Opt::VERSION,
            Opt::value(&["-p", "--profile"], "profile", Kind::Str),
            Opt::value(&["-c", "--config"], "config", Kind::Str),
            Opt::flag(&["--json"], "json"),
            Opt::value(&["--timeout"], "timeout", Kind::Float),
        ],
        subs: vec![
            sub("status", status_parser()),
            sub("wait-log", wait_log_parser()),
            sub("events", events_parser()),
            sub("wait", with_restore(wait_parser())),
            sub("hooks", hooks_parser()),
            sub("client-join", client_join_parser()),
            sub("client-leave", client_leave_parser()),
            sub("scenario", scenario_parser()),
            sub("force-slot", force_slot_parser()),
            sub("start-mission", with_restore(start_mission_parser())),
            sub("screenshot", screenshot_parser()),
            sub("record", record_parser()),
            sub("camera", with_restore(camera_parser())),
            sub("time-scale", with_restore(time_scale_parser())),
            sub("ps", Parser::bare("dcsctl ps", HELP_PS)),
            sub("start", Parser::bare("dcsctl start", HELP_START)),
            sub("stop", force_parser("dcsctl stop", HELP_STOP)),
            sub("restart", force_parser("dcsctl restart", HELP_RESTART)),
            sub("kill", Parser::bare("dcsctl kill", HELP_KILL)),
            sub("pause", Parser::bare("dcsctl pause", HELP_PAUSE)),
            sub("unpause", Parser::bare("dcsctl unpause", HELP_UNPAUSE)),
            sub("players", Parser::bare("dcsctl players", HELP_PLAYERS)),
            sub("kick", kick_parser()),
            sub("chat", chat_parser()),
            sub("mission", mission_parser()),
            sub("hook", hook_parser()),
            sub("profiles", Parser::bare("dcsctl profiles", HELP_PROFILES)),
            sub("call", with_restore(call_parser())),
            sub("trial", trial_parser()),
        ],
        subs_dest: Some("command"),
        defaults: vec![("timeout", json!(DEFAULT_TIMEOUT)), ("json", json!(false))],
        ..Parser::bare("dcsctl", HELP_ROOT)
    }
}

/// `sub.add_parser("status")`.
fn status_parser() -> Parser {
    Parser::bare("dcsctl status", HELP_STATUS)
}

/// The `wait-log` parser: a pattern and its four options.
fn wait_log_parser() -> Parser {
    Parser {
        opts: vec![
            Opt::HELP,
            Opt::value(&["--file"], "file", Kind::Str),
            Opt::value(&["--context"], "context", Kind::Int),
            Opt::flag(&["--from-end"], "from_end"),
            Opt::suppressed(&["--timeout"], "timeout"),
        ],
        pos: vec![Pos::one("pattern", Kind::Str)],
        defaults: vec![
            ("file", json!("dcs.log")),
            ("context", json!(2)),
            ("from_end", json!(false)),
        ],
        ..Parser::bare("dcsctl wait-log", HELP_WAIT_LOG)
    }
}

/// The `events` parser: optional `--after-seq`.
fn events_parser() -> Parser {
    Parser {
        opts: vec![
            Opt::HELP,
            Opt::value(&["--after-seq"], "after_seq", Kind::Int),
        ],
        ..Parser::bare("dcsctl events", HELP_EVENTS)
    }
}

/// The `wait` parser: one or more event names plus `--after-seq` and `--timeout`.
fn wait_parser() -> Parser {
    Parser {
        opts: vec![
            Opt::HELP,
            Opt::value(&["--after-seq"], "after_seq", Kind::Int),
            Opt::suppressed(&["--timeout"], "timeout"),
        ],
        pos: vec![Pos::many("events", Kind::Str)],
        ..Parser::bare("dcsctl wait", HELP_WAIT)
    }
}

/// The `hooks` parser and its `install`/`restore` subparsers.
fn hooks_parser() -> Parser {
    Parser {
        subs: vec![
            sub(
                "install",
                Parser {
                    pos: vec![Pos::many("files", Kind::Str)],
                    ..Parser::bare("dcsctl hooks install", HELP_HOOKS_INSTALL)
                },
            ),
            sub(
                "restore",
                Parser::bare("dcsctl hooks restore", HELP_HOOKS_RESTORE),
            ),
        ],
        subs_dest: Some("hooks_cmd"),
        ..Parser::bare("dcsctl hooks", HELP_HOOKS)
    }
}

/// The `client-join` parser.
fn client_join_parser() -> Parser {
    Parser {
        opts: vec![
            Opt::HELP,
            Opt::value(&["--port"], "port", Kind::Int),
            Opt::value(&["--password"], "password", Kind::Str),
            Opt::suppressed(&["--timeout"], "timeout"),
        ],
        pos: vec![Pos::one("host", Kind::Str)],
        defaults: vec![("port", json!(10308)), ("password", json!(""))],
        ..Parser::bare("dcsctl client-join", HELP_CLIENT_JOIN)
    }
}

/// The `client-leave` parser: only `--timeout`.
fn client_leave_parser() -> Parser {
    Parser {
        opts: vec![Opt::HELP, Opt::suppressed(&["--timeout"], "timeout")],
        ..Parser::bare("dcsctl client-leave", HELP_CLIENT_LEAVE)
    }
}

/// The `scenario` parser: a spec path and the required `--summary`.
fn scenario_parser() -> Parser {
    Parser {
        opts: vec![
            Opt::HELP,
            Opt::required(&["--summary"], "summary", Kind::Str),
        ],
        pos: vec![Pos::one("spec", Kind::Str)],
        ..Parser::bare("dcsctl scenario", HELP_SCENARIO)
    }
}

/// The `force-slot` parser: player, slot, and the `--side` choices.
fn force_slot_parser() -> Parser {
    Parser {
        opts: vec![Opt::HELP, Opt::value(&["--side"], "side", Kind::Side)],
        pos: vec![Pos::one("player", Kind::Str), Pos::one("slot", Kind::Str)],
        defaults: vec![("side", json!(2))],
        ..Parser::bare("dcsctl force-slot", HELP_FORCE_SLOT)
    }
}

/// The `start-mission` parser.
fn start_mission_parser() -> Parser {
    Parser {
        opts: vec![
            Opt::HELP,
            Opt::suppressed(&["--timeout"], "timeout"),
            Opt::value(&["--role-row"], "role_row", Kind::Int),
        ],
        defaults: vec![("role_row", json!(0))],
        ..Parser::bare("dcsctl start-mission", HELP_START_MISSION)
    }
}

/// The `screenshot` parser.
fn screenshot_parser() -> Parser {
    Parser {
        opts: vec![
            Opt::HELP,
            Opt::flag(&["--focus"], "focus"),
            Opt::value(&["--method"], "method", Kind::Str),
            Opt::flag(&["--restore"], "restore"),
        ],
        pos: vec![Pos::one("path", Kind::Str)],
        defaults: vec![
            ("focus", json!(false)),
            ("method", json!("wgc")),
            ("restore", json!(false)),
        ],
        ..Parser::bare("dcsctl screenshot", HELP_SCREENSHOT)
    }
}

/// The `record` parser: `start`, `stop`, or `output (--seconds N | --until EVENT)`.
fn record_parser() -> Parser {
    Parser {
        opts: vec![
            Opt::HELP,
            Opt::value(&["--seconds"], "seconds", Kind::Float),
            Opt::value(&["--until"], "until", Kind::AppendStr),
            Opt::suppressed(&["--timeout"], "timeout"),
            Opt::value(&["--fps"], "fps", Kind::Int),
            Opt::value(&["--max-seconds"], "max_seconds", Kind::Int),
            Opt::flag(&["--restore"], "restore"),
        ],
        pos: vec![Pos::one("output", Kind::Str)],
        subs: vec![
            sub("start", record_start_parser()),
            sub("stop", record_stop_parser()),
        ],
        defaults: vec![
            ("fps", json!(record::DEFAULT_FPS)),
            ("max_seconds", json!(record::DEFAULT_MAX_SECONDS)),
            ("restore", json!(false)),
        ],
        ..Parser::bare("dcsctl record", HELP_RECORD)
    }
}

fn record_start_parser() -> Parser {
    Parser {
        opts: vec![
            Opt::HELP,
            Opt::value(&["--fps"], "fps", Kind::Int),
            Opt::value(&["--max-seconds"], "max_seconds", Kind::Int),
            Opt::flag(&["--restore"], "restore"),
        ],
        pos: vec![Pos::one("output", Kind::Str)],
        defaults: vec![
            ("fps", json!(record::DEFAULT_FPS)),
            ("max_seconds", json!(record::DEFAULT_MAX_SECONDS)),
            ("restore", json!(false)),
        ],
        ..Parser::bare("dcsctl record start", HELP_RECORD_START)
    }
}

fn record_stop_parser() -> Parser {
    Parser {
        opts: vec![Opt::HELP, Opt::value(&["--id"], "id", Kind::Str)],
        ..Parser::bare("dcsctl record stop", HELP_RECORD_STOP)
    }
}

/// The `stop`/`restart` parsers: one `--force` flag each.
fn force_parser(prog: &'static str, help: &'static str) -> Parser {
    Parser {
        opts: vec![Opt::HELP, Opt::flag(&["--force"], "force")],
        defaults: vec![("force", json!(false))],
        ..Parser::bare(prog, help)
    }
}

/// The `kick` parser: a numeric `id` and `--message`/`-m`.
fn kick_parser() -> Parser {
    Parser {
        opts: vec![
            Opt::HELP,
            Opt::value(&["--message", "-m"], "message", Kind::Str),
        ],
        pos: vec![Pos::one("id", Kind::Int)],
        defaults: vec![("message", json!("Kicked by dcsctl"))],
        ..Parser::bare("dcsctl kick", HELP_KICK)
    }
}

/// The `chat` parser.
fn chat_parser() -> Parser {
    Parser {
        pos: vec![Pos::one("message", Kind::Str)],
        ..Parser::bare("dcsctl chat", HELP_CHAT)
    }
}

/// The `camera` parser: `set` (no abbreviation, required triple, mutually
/// exclusive direction group) plus `get` and `release`.
fn camera_parser() -> Parser {
    Parser {
        subs: vec![
            sub(
                "set",
                Parser {
                    opts: vec![
                        Opt::HELP,
                        Opt {
                            nargs: 3,
                            required: true,
                            ..Opt::value(&["--pos"], "pos", Kind::Float)
                        },
                        Opt::triple(&["--target"], "target", Kind::Float),
                        Opt::triple(&["--forward"], "forward", Kind::Float),
                        Opt::value(&["--zoom-steps"], "zoom_steps", Kind::Int),
                    ],
                    group: Some(Group {
                        dests: ["target", "forward"],
                        required: true,
                    }),
                    allow_abbrev: false,
                    ..Parser::bare("dcsctl camera set", HELP_CAMERA_SET)
                },
            ),
            sub("get", Parser::bare("dcsctl camera get", HELP_CAMERA_GET)),
            sub(
                "release",
                Parser::bare("dcsctl camera release", HELP_CAMERA_RELEASE),
            ),
            sub(
                "view",
                Parser {
                    opts: vec![Opt::HELP, Opt::value(&["--unit"], "unit", Kind::Str)],
                    pos: vec![Pos::one("name", Kind::Str)],
                    ..Parser::bare("dcsctl camera view", HELP_CAMERA_VIEW)
                },
            ),
            sub(
                "move",
                Parser {
                    opts: vec![
                        Opt::HELP,
                        Opt::value(&["--yaw"], "yaw", Kind::Float),
                        Opt::value(&["--pitch"], "pitch", Kind::Float),
                        Opt::value(&["--zoom"], "zoom", Kind::Int),
                        Opt::value(&["--distance"], "distance", Kind::Float),
                    ],
                    ..Parser::bare("dcsctl camera move", HELP_CAMERA_MOVE)
                },
            ),
        ],
        subs_dest: Some("camera_cmd"),
        ..Parser::bare("dcsctl camera", HELP_CAMERA)
    }
}

/// The `time-scale` parser: `get`, `set FACTOR` and `reset`.
fn time_scale_parser() -> Parser {
    Parser {
        subs: vec![
            sub(
                "get",
                Parser::bare("dcsctl time-scale get", HELP_TIME_SCALE_GET),
            ),
            sub(
                "set",
                Parser {
                    pos: vec![Pos::one("factor", Kind::Float)],
                    ..Parser::bare("dcsctl time-scale set", HELP_TIME_SCALE_SET)
                },
            ),
            sub(
                "reset",
                Parser::bare("dcsctl time-scale reset", HELP_TIME_SCALE_RESET),
            ),
        ],
        subs_dest: Some("time_scale_cmd"),
        ..Parser::bare("dcsctl time-scale", HELP_TIME_SCALE)
    }
}

/// The `mission` parser and its eight subparsers.
fn mission_parser() -> Parser {
    let temporary = |name: &'static str, help: &'static str| Parser {
        opts: vec![Opt::HELP, Opt::flag(&["--temporary"], "temporary")],
        pos: vec![Pos::one("path", Kind::Str)],
        defaults: vec![("temporary", json!(false))],
        ..Parser::bare(name, help)
    };
    let indexed = |name: &'static str, help: &'static str| Parser {
        opts: vec![Opt::HELP, Opt::flag(&["--temporary"], "temporary")],
        pos: vec![Pos::one("index", Kind::Int)],
        defaults: vec![("temporary", json!(false))],
        ..Parser::bare(name, help)
    };
    Parser {
        subs: vec![
            sub(
                "list",
                Parser::bare("dcsctl mission list", HELP_MISSION_LIST),
            ),
            sub(
                "next",
                Parser::bare("dcsctl mission next", HELP_MISSION_NEXT),
            ),
            sub(
                "stop",
                Parser::bare("dcsctl mission stop", HELP_MISSION_STOP),
            ),
            sub(
                "restore",
                Parser::bare("dcsctl mission restore", HELP_MISSION_RESTORE),
            ),
            sub(
                "load",
                Parser {
                    opts: vec![Opt::HELP, Opt::flag(&["--restart"], "restart")],
                    pos: vec![Pos::one("path", Kind::Str)],
                    defaults: vec![("restart", json!(false))],
                    ..Parser::bare("dcsctl mission load", HELP_MISSION_LOAD)
                },
            ),
            sub("add", temporary("dcsctl mission add", HELP_MISSION_ADD)),
            sub(
                "run",
                Parser {
                    pos: vec![Pos::one("index", Kind::Int)],
                    ..Parser::bare("dcsctl mission run", HELP_MISSION_RUN)
                },
            ),
            sub("rm", indexed("dcsctl mission rm", HELP_MISSION_RM)),
        ],
        subs_dest: Some("mission_cmd"),
        ..Parser::bare("dcsctl mission", HELP_MISSION)
    }
}

/// The `hook` parser and its three subparsers.
fn hook_parser() -> Parser {
    Parser {
        subs: vec![
            sub(
                "install",
                Parser::bare("dcsctl hook install", HELP_HOOK_INSTALL),
            ),
            sub(
                "uninstall",
                Parser::bare("dcsctl hook uninstall", HELP_HOOK_UNINSTALL),
            ),
            sub("ping", Parser::bare("dcsctl hook ping", HELP_HOOK_PING)),
        ],
        subs_dest: Some("hook_cmd"),
        ..Parser::bare("dcsctl hook", HELP_HOOK)
    }
}

/// The `call` parser: a hook method, one JSON params source (mutually
/// exclusive, and optional: with neither option the request carries no args),
/// and its own `--timeout`. Unlike the polling commands, which inherit the
/// top-level 45 s (`argparse.SUPPRESS`), `call` seeds the hook-call default
/// [`client::DEFAULT_TIMEOUT`], as its help text states, so a top-level
/// `--timeout` is replaced by 5 s unless `call` is given one.
fn call_parser() -> Parser {
    Parser {
        opts: vec![
            Opt::HELP,
            Opt::value(&["--params"], "params", Kind::Str),
            Opt::value(&["--params-file"], "params_file", Kind::Str),
            Opt::value(&["--timeout"], "timeout", Kind::Float),
        ],
        pos: vec![Pos::one("method", Kind::Str)],
        group: Some(Group {
            dests: ["params", "params_file"],
            required: false,
        }),
        defaults: vec![("timeout", json!(client::DEFAULT_TIMEOUT.as_secs_f64()))],
        ..Parser::bare("dcsctl call", HELP_CALL)
    }
}

/// `sub.add_parser("trial")`: the mission, then the ordered `--script` and
/// `--code` steps and the run bounds. `--keep-going` inverts the
/// `stop_on_error` of the control operation, and `--timeout` follows the top
/// level as `mission load`'s process-exit wait does (`argparse.SUPPRESS`).
fn trial_parser() -> Parser {
    Parser {
        opts: vec![
            Opt::HELP,
            Opt::value(&["--script"], "steps", Kind::StepFile),
            Opt::value(&["--code"], "steps", Kind::StepCode),
            Opt::value(&["--seconds"], "seconds", Kind::Int),
            Opt::value(&["--until-event"], "until_event", Kind::Str),
            Opt::value(&["--until-grace"], "until_grace", Kind::Float),
            Opt::flag(&["--keep-going"], "keep_going"),
            Opt::value(&["--event-pattern"], "event_pattern", Kind::Str),
            Opt::flag(&["--stop"], "stop"),
            Opt::suppressed(&["--timeout"], "timeout"),
        ],
        pos: vec![Pos::one("mission", Kind::Str)],
        defaults: vec![
            ("seconds", json!(trial::DEFAULT_SECONDS)),
            ("until_grace", json!(trial::DEFAULT_UNTIL_GRACE)),
            ("event_pattern", json!(trial::DEFAULT_EVENT_PATTERN)),
            ("keep_going", json!(false)),
            ("stop", json!(false)),
        ],
        ..Parser::bare("dcsctl trial", HELP_TRIAL)
    }
}

/// A parsed command line: the value each destination ended with (a repeated
/// option keeps the last value, as argparse does) and the subcommand path
/// taken, e.g. `["camera", "set"]`.
#[derive(Default)]
struct Args {
    slots: Vec<(&'static str, Value)>,
    command: Vec<&'static str>,
}

impl Args {
    /// Store `value` under `dest`, replacing any earlier value.
    fn set(&mut self, dest: &'static str, value: Value) {
        match self.slots.iter_mut().rev().find(|(name, _)| *name == dest) {
            Some(slot) => slot.1 = value,
            None => self.slots.push((dest, value)),
        }
    }

    fn get(&self, dest: &str) -> Option<&Value> {
        self.slots
            .iter()
            .rev()
            .find(|(name, _)| *name == dest)
            .map(|(_, value)| value)
    }

    /// Whether a value was supplied, which is how argparse's
    /// `default=argparse.SUPPRESS` options and its `default=None` options read.
    fn has(&self, dest: &str) -> bool {
        self.get(dest).is_some()
    }

    /// A string value; absent reads as the empty string.
    fn string(&self, dest: &str) -> String {
        self.get(dest)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    /// A string option that may be absent, so `None` reaches the same default
    /// Python's `getattr(ns, "path", None)` gives.
    fn opt_string(&self, dest: &str) -> Option<String> {
        self.get(dest)
            .map(|value| value.as_str().unwrap_or_default().to_owned())
    }

    fn float(&self, dest: &str) -> f64 {
        self.get(dest).and_then(Value::as_f64).unwrap_or_default()
    }

    fn int(&self, dest: &str) -> i64 {
        self.get(dest).and_then(Value::as_i64).unwrap_or_default()
    }

    /// `action="store_true"`: seeded `false`, stored `true`.
    fn flag(&self, dest: &str) -> bool {
        self.get(dest).and_then(Value::as_bool).unwrap_or(false)
    }

    /// A `nargs=3` float option as `control`'s world vectors expect them.
    fn triple(&self, dest: &str) -> Vec<f64> {
        self.get(dest)
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_f64).collect())
            .unwrap_or_default()
    }

    /// `--json`, valid on every command.
    fn json(&self) -> bool {
        self.flag("json")
    }

    /// The effective `--timeout`: the top-level value (default 45.0) unless a
    /// subcommand that takes one was given it.
    fn timeout(&self) -> f64 {
        self.float("timeout")
    }
}

/// Parse `tokens` for `parser` into `args`, printing help, the version, and
/// usage errors the way argparse's `print_help`, `print_usage` and `error` do.
///
/// `ControlFlow::Break` carries the code of an early exit: 0 for `-h`/`--help`
/// and `--version`, 2 for a usage error. The `Continue` value is the list of
/// tokens this parser did not recognise, which Python propagates from a
/// subparser to the top parser, the only parser that reports them.
fn parse(
    parser: &Parser,
    tokens: &[String],
    args: &mut Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ControlFlow<i32, Vec<String>> {
    for (dest, value) in &parser.defaults {
        args.set(dest, value.clone());
    }
    let mut extras: Vec<String> = Vec::new();
    let mut next_pos = 0usize;
    let mut position_only = false;
    let mut index = 0usize;
    while index < tokens.len() {
        let token = &tokens[index];
        if token == "--" {
            position_only = true;
            index += 1;
            continue;
        }
        if !position_only && is_option_like(token) {
            if matches!(resolve(parser, token), Found::None) {
                // Python's `extras.append(arg_string)`: an option this parser
                // does not know goes back to the top parser to report.
                extras.push(token.clone());
                index += 1;
                continue;
            }
            index = consume_option(parser, tokens, index, args, out, err)?;
            continue;
        }
        if !parser.subs.is_empty()
            && (next_pos == parser.pos.len()
                || (next_pos == 0 && parser.subs.iter().any(|sub| sub.name == token)))
        {
            let Some(found) = parser.subs.iter().find(|sub| sub.name == token) else {
                return ControlFlow::Break(usage_error(
                    parser,
                    err,
                    &format!(
                        "argument {}: invalid choice: {} (choose from {})",
                        parser.subs_dest.unwrap_or("command"),
                        pyfmt::repr_str(token),
                        parser.choice_names()
                    ),
                ));
            };
            args.command.push(found.name);
            // Python's subparsers action is `nargs=PARSER`: the subparser gets
            // every remaining token, and reports nothing of its own that the
            // top parser will not hear about.
            let child = parse(&found.parser, &tokens[index + 1..], args, out, err)?;
            extras.extend(child);
            return ControlFlow::Continue(extras);
        }
        if next_pos < parser.pos.len() {
            let pos = &parser.pos[next_pos];
            let mut values = Vec::new();
            if pos.many {
                while index < tokens.len() {
                    if tokens[index] == "--" {
                        index += 1;
                        continue;
                    }
                    if is_option_like(&tokens[index]) {
                        break;
                    }
                    values.push(tokens[index].clone());
                    index += 1;
                }
            } else {
                values.push(token.clone());
                index += 1;
            }
            let mut converted = Vec::with_capacity(values.len());
            for value in &values {
                converted.push(convert(pos.kind, value, pos.dest, parser, err)?);
            }
            // `nargs="+"` stores a list, even of one value.
            let stored = if pos.many {
                Value::Array(converted)
            } else {
                converted.remove(0)
            };
            args.set(pos.dest, stored);
            next_pos += 1;
            continue;
        }
        extras.push(token.clone());
        index += 1;
    }
    let mut required: Vec<String> = Vec::new();
    for pos in &parser.pos {
        if !args.has(pos.dest) {
            required.push(pos.dest.to_owned());
        }
    }
    for opt in &parser.opts {
        if opt.required && !args.has(opt.dest) {
            required.push(opt.name());
        }
    }
    if let Some(dest) = parser.subs_dest {
        required.push(dest.to_owned());
    }
    if !required.is_empty() {
        return ControlFlow::Break(usage_error(
            parser,
            err,
            &format!(
                "the following arguments are required: {}",
                required.join(", ")
            ),
        ));
    }
    if let Some(group) = &parser.group {
        if group.required && !group.dests.iter().any(|dest| args.has(dest)) {
            return ControlFlow::Break(usage_error(
                parser,
                err,
                &format!(
                    "one of the arguments {} is required",
                    group
                        .dests
                        .iter()
                        .map(|dest| parser.option_by_dest(dest).name())
                        .collect::<Vec<_>>()
                        .join(" ")
                ),
            ));
        }
    }
    ControlFlow::Continue(extras)
}

/// Consume the option token at `index` and return the index of the next token
/// after it. An option string the parser does not know becomes an extra, as
/// Python's `extras.append(arg_string)` does.
fn consume_option(
    parser: &Parser,
    tokens: &[String],
    index: usize,
    args: &mut Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ControlFlow<i32, usize> {
    let token = &tokens[index];
    let found = resolve(parser, token);
    let (opt, explicit) = match found {
        Found::None => return ControlFlow::Continue(index + 1),
        Found::Ambiguous(matches) => {
            return ControlFlow::Break(usage_error(
                parser,
                err,
                &format!(
                    "ambiguous option: {token} could match {}",
                    matches.join(", ")
                ),
            ))
        }
        Found::Option { index, explicit } => (&parser.opts[index], explicit),
    };
    let name = opt.name();
    match opt.kind {
        Kind::Help => {
            let _ = write!(out, "{}", parser.help);
            return ControlFlow::Break(0);
        }
        Kind::Version => {
            let _ = writeln!(out, "dcsctl {}", crate::version());
            return ControlFlow::Break(0);
        }
        Kind::Flag => {
            if let Some(text) = explicit {
                return ControlFlow::Break(usage_error(
                    parser,
                    err,
                    &format!(
                        "argument {name}: ignored explicit argument {}",
                        pyfmt::repr_str(&text)
                    ),
                ));
            }
            args.set(opt.dest, json!(true));
            return ControlFlow::Continue(index + 1);
        }
        _ => {}
    }
    let mut values: Vec<String> = Vec::new();
    let mut next = index + 1;
    if let Some(text) = explicit {
        // Python matches an explicit argument against a single value, so
        // `--pos=1` reports the triple's own need.
        if opt.nargs != 1 {
            return ControlFlow::Break(usage_error(parser, err, &expected_message(opt, &name)));
        }
        values.push(text);
    } else {
        while values.len() < opt.nargs && next < tokens.len() {
            if tokens[next] == "--" {
                next += 1;
                continue;
            }
            if is_option_like(&tokens[next]) {
                break;
            }
            values.push(tokens[next].clone());
            next += 1;
        }
    }
    if values.len() != opt.nargs {
        return ControlFlow::Break(usage_error(parser, err, &expected_message(opt, &name)));
    }
    let mut converted: Vec<Value> = Vec::with_capacity(values.len());
    for value in &values {
        converted.push(convert(opt.kind, value, &name, parser, err)?);
    }
    if let Some(group) = &parser.group {
        if group.dests.contains(&opt.dest) {
            for other in group.dests {
                if *other != *opt.dest && args.has(other) {
                    return ControlFlow::Break(usage_error(
                        parser,
                        err,
                        &format!(
                            "argument {name}: not allowed with argument {}",
                            parser.option_by_dest(other).name()
                        ),
                    ));
                }
            }
        }
    }
    let stored = if opt.nargs == 1 {
        converted[0].clone()
    } else {
        Value::Array(converted)
    };
    if opt.kind == Kind::AppendStr {
        let mut items = args
            .get(opt.dest)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if let Some(text) = stored.as_str() {
            for part in text.split(',') {
                let trimmed = part.trim();
                if !trimmed.is_empty() {
                    items.push(json!(trimmed));
                }
            }
        }
        args.set(opt.dest, Value::Array(items));
        return ControlFlow::Continue(next);
    }
    if matches!(opt.kind, Kind::StepFile | Kind::StepCode) {
        // argparse `action="append"`: every occurrence joins the list, so the
        // command-line order of `--script` and `--code` is the load order.
        let mut steps = args
            .get("steps")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let key = if opt.kind == Kind::StepFile {
            "file"
        } else {
            "code"
        };
        steps.push(pyfmt::object(vec![(key.to_owned(), stored)]));
        args.set("steps", Value::Array(steps));
        return ControlFlow::Continue(next);
    }
    args.set(opt.dest, stored);
    ControlFlow::Continue(next)
}

/// The `expected ... argument(s)` text of argparse's `_match_argument`:
/// `expected one argument` for one value, `expected 3 arguments` for three.
fn expected_message(opt: &Opt, name: &str) -> String {
    let need = if opt.nargs == 1 {
        "one".to_owned()
    } else {
        opt.nargs.to_string()
    };
    let plural = if opt.nargs == 1 { "" } else { "s" };
    format!("argument {name}: expected {need} argument{plural}")
}

/// What an option token resolved to: the parser's option (by index, so the
/// parser owns it), plus a value attached with `--opt=value` or glued to a
/// short option (`-pfoo`).
enum Found {
    /// No option of this parser matches, so the token becomes an extra.
    None,
    /// An abbreviation that matches several option strings, listed in the
    /// parser's definition order, as argparse lists them.
    Ambiguous(Vec<&'static str>),
    Option {
        index: usize,
        explicit: Option<String>,
    },
}

/// Resolve `token` against `parser` the way argparse's `_parse_optional` does:
/// the exact string, then the part before an `=`, then (when the parser allows
/// abbreviations) unique prefixes, including a value glued to a short option.
fn resolve(parser: &Parser, token: &str) -> Found {
    let exact = |text: &str| {
        parser
            .opts
            .iter()
            .enumerate()
            .find(|(_, opt)| opt.names.contains(&text))
            .map(|(index, _)| index)
    };
    if let Some(index) = exact(token) {
        return Found::Option {
            index,
            explicit: None,
        };
    }
    if let Some(position) = token.find('=') {
        if let Some(index) = exact(&token[..position]) {
            return Found::Option {
                index,
                explicit: Some(token[position + 1..].to_owned()),
            };
        }
    }
    if !parser.allow_abbrev {
        return Found::None;
    }
    let mut matches: Vec<&'static str> = Vec::new();
    let mut picked: Vec<(usize, Option<String>)> = Vec::new();
    if token.starts_with("--") {
        // A long option: prefix-match its strings, with the value after `=`.
        let (prefix, explicit) = match token.find('=') {
            Some(position) => (&token[..position], Some(token[position + 1..].to_owned())),
            None => (token, None),
        };
        for (index, opt) in parser.opts.iter().enumerate() {
            for name in opt.names {
                if name.starts_with(prefix) {
                    matches.push(name);
                    picked.push((index, explicit.clone()));
                }
            }
        }
    } else {
        // A short option: an exact two-character string carries the rest of the
        // token as its value, and a longer prefix may name the option itself.
        for (index, opt) in parser.opts.iter().enumerate() {
            for name in opt.names {
                if name.len() == 2 && name.starts_with('-') && token.starts_with(name) {
                    matches.push(name);
                    picked.push((index, Some(token[2..].to_owned())));
                } else if name.starts_with(token) {
                    matches.push(name);
                    picked.push((index, None));
                }
            }
        }
    }
    if matches.len() > 1 {
        return Found::Ambiguous(matches);
    }
    match picked.into_iter().next() {
        Some((index, explicit)) => Found::Option { index, explicit },
        None => Found::None,
    }
}

/// Convert one token to a value the way argparse's `_get_value` and
/// `_check_value` do, so a bad number reads `argument --context: invalid int
/// value: 'x'` and a bad `choices` entry reads `invalid choice: 3 (choose
/// from 0, 1, 2)`, each with the parser's own usage.
fn convert(
    kind: Kind,
    text: &str,
    name: &str,
    parser: &Parser,
    err: &mut dyn Write,
) -> ControlFlow<i32, Value> {
    let bad = |kind_name: &str, err: &mut dyn Write| -> ControlFlow<i32, Value> {
        ControlFlow::Break(usage_error(
            parser,
            err,
            &format!(
                "argument {name}: invalid {kind_name} value: {}",
                pyfmt::repr_str(text)
            ),
        ))
    };
    match kind {
        Kind::Str | Kind::AppendStr => ControlFlow::Continue(json!(text)),
        Kind::Int => match py_int(text) {
            Some(value) => ControlFlow::Continue(json!(value)),
            None => bad("int", err),
        },
        Kind::Float => match py_float(text) {
            Some(value) => ControlFlow::Continue(json!(value)),
            None => bad("float", err),
        },
        Kind::Side => match py_int(text) {
            None => bad("int", err),
            Some(value) if (0..=2).contains(&value) => ControlFlow::Continue(json!(value)),
            Some(value) => ControlFlow::Break(usage_error(
                parser,
                err,
                &format!("argument {name}: invalid choice: {value} (choose from 0, 1, 2)"),
            )),
        },
        Kind::StepFile | Kind::StepCode => ControlFlow::Continue(json!(text)),
        Kind::Flag | Kind::Help | Kind::Version => {
            unreachable!("handled before any value is read")
        }
    }
}

/// Python's `_negative_number_matcher` (`^-\d+$|^-\d*\.\d+$`): a token it
/// matches is a positional or a value, because no option string here looks
/// like a negative number.
fn is_negative_number(token: &str) -> bool {
    let all_digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let body = &token[1..];
    all_digits(body)
        || body.split_once('.').is_some_and(|(head, tail)| {
            head.bytes().all(|b| b.is_ascii_digit()) && all_digits(tail)
        })
}

/// Whether `token` starts an option. Python's rule: it must begin with `-`, be
/// more than one character, contain no space, and not read as a negative
/// number, so `-1` is a value and `-x 5` is a positional.
fn is_option_like(token: &str) -> bool {
    let Some(rest) = token.strip_prefix('-') else {
        return false;
    };
    if rest.is_empty() || token.contains(' ') {
        return false;
    }
    !is_negative_number(token)
}

/// Python's `int()` on ASCII text: surrounding whitespace, a sign, and
/// underscores between digits. A value past `i64` saturates, as `scenario`'s
/// mission index does; past `i128` there is no value to saturate, so the
/// caller reports `invalid int value` where Python's unbounded `int()` accepts.
fn py_int(text: &str) -> Option<i64> {
    let body = text.trim_matches(|c: char| c.is_ascii_whitespace());
    let (negative, digits) = match body.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, body.strip_prefix('+').unwrap_or(body)),
    };
    let sign: i128 = if negative { -1 } else { 1 };
    if digits.is_empty() {
        return None;
    }
    let bytes = digits.as_bytes();
    if !bytes.iter().all(|b| b.is_ascii_digit() || *b == b'_') {
        return None;
    }
    for (position, byte) in bytes.iter().enumerate() {
        if *byte == b'_'
            && !(position > 0
                && bytes[position - 1].is_ascii_digit()
                && bytes.get(position + 1).is_some_and(u8::is_ascii_digit))
        {
            return None;
        }
    }
    let cleaned: String = digits.chars().filter(|c| *c != '_').collect();
    let value: i128 = sign * cleaned.parse::<i128>().ok()?;
    Some(value.clamp(i64::MIN as i128, i64::MAX as i128) as i64)
}

/// Python's `float()` on ASCII text: surrounding whitespace, a sign, `inf`,
/// `infinity` and `nan` in any case, exponents, and underscores between digits.
fn py_float(text: &str) -> Option<f64> {
    let body = text.trim_matches(|c: char| c.is_ascii_whitespace());
    let (negative, rest) = match body.strip_prefix('-') {
        Some(after) => (true, after),
        None => (false, body.strip_prefix('+').unwrap_or(body)),
    };
    let sign = if negative { -1.0 } else { 1.0 };
    if rest.eq_ignore_ascii_case("inf") || rest.eq_ignore_ascii_case("infinity") {
        return Some(sign * f64::INFINITY);
    }
    if rest.eq_ignore_ascii_case("nan") {
        return Some(f64::NAN);
    }
    if !is_decimal_form(rest) {
        return None;
    }
    let cleaned: String = rest.chars().filter(|c| *c != '_').collect();
    cleaned.parse::<f64>().ok().map(|value| sign * value)
}

/// The decimal grammar Python accepts after the sign: digits with at most one
/// `.` and at least one digit, and an optional exponent. Underscores are
/// allowed only between digits, which is checked here too.
fn is_decimal_form(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    for (position, byte) in bytes.iter().enumerate() {
        match byte {
            b'0'..=b'9' => {}
            b'.' | b'e' | b'E' | b'+' | b'-' => {}
            b'_' => {
                let before = position > 0 && bytes[position - 1].is_ascii_digit();
                let after = bytes.get(position + 1).is_some_and(u8::is_ascii_digit);
                if !(before && after) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    if !bytes.iter().any(|b| b.is_ascii_digit()) {
        return false;
    }
    let cleaned: String = text.chars().filter(|c| *c != '_').collect();
    let mantissa = cleaned.split(['e', 'E']).next().unwrap_or("");
    if !mantissa.contains('.') {
        return mantissa
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-'));
    }
    let parts: Vec<&str> = mantissa.split('.').collect();
    parts.len() == 2
        && parts
            .iter()
            .all(|part| part.is_empty() || part.bytes().all(|b| b.is_ascii_digit()))
}

impl Parser {
    /// The option that stores into `dest`, for the mutual-exclusion message.
    fn option_by_dest(&self, dest: &str) -> &Opt {
        self.opts
            .iter()
            .find(|opt| opt.dest == dest)
            .unwrap_or(&Opt::HELP)
    }
}

/// Python's `parser.error`: this parser's usage, then its own
/// `<prog>: error: <message>` line, to stderr, with exit code 2.
fn usage_error(parser: &Parser, err: &mut dyn Write, message: &str) -> i32 {
    let _ = writeln!(err, "{}{}: error: {message}", parser.usage(), parser.prog);
    2
}

/// Python's `_err`: the one-line `dcsctl: <text>` form on stderr, exit 1. The
/// same form covers every exception Python lets escape to a traceback, which
/// is why its exit code is 1 and its text is one line.
fn fail(err: &mut dyn Write, text: &str) -> i32 {
    let _ = writeln!(err, "dcsctl: {text}");
    1
}

/// Python's `_emit`: a JSON string value is printed raw without `--json` and as
/// a JSON string with it; anything else is printed as indented JSON.
fn emit(out: &mut dyn Write, value: &Value, as_json: bool) {
    let text = match value {
        Value::String(text) if !as_json => text.clone(),
        other => pyfmt::dumps_indent(other),
    };
    let _ = writeln!(out, "{text}");
}

/// The value `_run` renders: an object result that carries a `message` key is
/// replaced by that message, which keeps the CLI's own human text while `--json`
/// renders it as a JSON string.
fn message_of(result: &Value) -> &Value {
    match result {
        Value::Object(map) => map.get("message").unwrap_or(result),
        other => other,
    }
}

/// Python's `_run`: perform `operation`, render its result, and map the errors
/// the CLI catches (control, hook, harness, process, settings, config, OS) to
/// the one-line form.
fn run_op(
    args: &Args,
    operation: impl FnOnce() -> Result<Value, ControlError>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    match operation() {
        Err(e) => fail(err, &e.to_string()),
        Ok(result) => {
            emit(out, message_of(&result), args.json());
            0
        }
    }
}

/// The binary's entry point: the real arguments, the real streams, and a real
/// `DcsControl`.
pub fn main() -> i32 {
    let argv: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    if argv.first().map(String::as_str) == Some("record-worker") {
        return run_record_worker(&argv[1..]);
    }
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    run(
        &argv,
        &|config| DcsControl::new(config),
        &mut stdout,
        &mut stderr,
    )
}

fn run_record_worker(argv: &[String]) -> i32 {
    let mut id = None;
    let mut pid = None;
    let mut output = None;
    let mut fps = record::DEFAULT_FPS;
    let mut max_seconds = record::DEFAULT_MAX_SECONDS;
    let mut state_dir = None;
    let mut ready_file = None;
    let mut restore = false;
    let mut i = 0;
    while i < argv.len() {
        match argv[i].as_str() {
            "--id" if i + 1 < argv.len() => {
                i += 1;
                id = Some(argv[i].clone());
            }
            "--pid" if i + 1 < argv.len() => {
                i += 1;
                pid = argv[i].parse().ok();
            }
            "--output" if i + 1 < argv.len() => {
                i += 1;
                output = Some(std::path::PathBuf::from(&argv[i]));
            }
            "--fps" if i + 1 < argv.len() => {
                i += 1;
                if let Ok(v) = argv[i].parse() {
                    fps = v;
                }
            }
            "--max-seconds" if i + 1 < argv.len() => {
                i += 1;
                if let Ok(v) = argv[i].parse() {
                    max_seconds = v;
                }
            }
            "--state-dir" if i + 1 < argv.len() => {
                i += 1;
                state_dir = Some(std::path::PathBuf::from(&argv[i]));
            }
            "--ready-file" if i + 1 < argv.len() => {
                i += 1;
                ready_file = Some(std::path::PathBuf::from(&argv[i]));
            }
            "--restore" => restore = true,
            _ => {}
        }
        i += 1;
    }
    let (Some(id), Some(pid), Some(output), Some(state_dir), Some(ready_file)) =
        (id, pid, output, state_dir, ready_file)
    else {
        eprintln!("dcsctl record-worker: missing required arguments");
        return 2;
    };
    let args = record::WorkerArgs {
        id,
        pid,
        output,
        fps,
        max_seconds,
        state_dir,
        ready_file,
        restore,
    };
    match record::run_worker(&args) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("dcsctl record-worker: {e}");
            1
        }
    }
}

/// Parse `argv` (which excludes the program name), load the config, resolve the
/// profile, and run one command, returning the process exit code.
///
/// The order follows Python's `main()`: parse first, so help, `--version` and
/// usage errors need no config; then `config::load(-c)`; then
/// `cfg.profile(-p)`; then dispatch. `make` builds the control surface from the
/// loaded config, so a test can hand back one built on `control`'s fakes.
///
/// Every byte written to `out` or `err` passes through [`Crlf`], and the
/// streams are flushed before returning.
pub fn run(
    argv: &[String],
    make: &dyn Fn(Config) -> DcsControl,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let mut out = Crlf(out);
    let mut err = Crlf(err);
    let parser = root_parser();
    let mut args = Args::default();
    let extras = match parse(&parser, argv, &mut args, &mut out, &mut err) {
        ControlFlow::Continue(extras) => extras,
        ControlFlow::Break(code) => return code,
    };
    if !extras.is_empty() {
        // Only the top parser reports arguments nobody consumed, with its own usage.
        return usage_error(
            &parser,
            &mut err,
            &format!("unrecognized arguments: {}", extras.join(" ")),
        );
    }
    let config = match Config::load(args.opt_string("config").as_deref()) {
        Ok(config) => config,
        Err(e) => return fail(&mut err, &e.to_string()),
    };
    let profile = match config.profile(args.opt_string("profile").as_deref()) {
        Ok(profile) => profile,
        Err(e) => return fail(&mut err, &e.to_string()),
    };
    let control = make(config);
    let code = dispatch(&control, &profile, &args, &mut out, &mut err);
    let _ = out.flush();
    let _ = err.flush();
    code
}

/// Route the parsed command: the same table Python's `set_defaults(func=...)`
/// builds, with one private function per `cmd_*`.
fn dispatch(
    control: &DcsControl,
    profile: &Profile,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    if matches!(
        args.command.first().copied(),
        Some("wait" | "start-mission" | "camera" | "time-scale" | "call")
    ) {
        if let Err(error) = control.restore_client_window(profile, args.flag("restore")) {
            return fail(err, &error.to_string());
        }
    }
    match args.command.first().copied().unwrap_or("") {
        "status" => cmd_status(control, profile, args, out, err),
        "wait-log" => cmd_wait_log(control, profile, args, out, err),
        "events" => cmd_events(control, profile, args, out, err),
        "wait" => cmd_wait(control, profile, args, out, err),
        "hooks" => cmd_hooks(control, profile, args, out, err),
        "client-join" | "client-leave" | "force-slot" | "start-mission" | "screenshot" => {
            cmd_harness(control, profile, args, out, err)
        }
        "record" => cmd_record(control, profile, args, out, err),
        "scenario" => cmd_scenario(control, profile, args, out, err),
        "camera" => cmd_camera(control, profile, args, out, err),
        "time-scale" => cmd_time_scale(control, profile, args, out, err),
        "ps" => cmd_ps(control, args, out, err),
        "start" => cmd_start(control, profile, args, out, err),
        "stop" => cmd_stop(control, profile, args, out, err),
        "restart" => cmd_restart(control, profile, args, out, err),
        "kill" => cmd_kill(control, profile, args, out, err),
        "pause" => cmd_pause(control, profile, args, out, err),
        "unpause" => cmd_unpause(control, profile, args, out, err),
        "players" => cmd_players(control, profile, args, out, err),
        "kick" => cmd_kickplayer(control, profile, args, out, err),
        "chat" => cmd_chat(control, profile, args, out, err),
        "mission" => cmd_mission(control, profile, args, out, err),
        "hook" => cmd_hook(control, profile, args, out, err),
        "profiles" => cmd_profiles(control, args, out, err),
        "call" => cmd_call(control, profile, args, out, err),
        "trial" => cmd_trial(control, profile, args, out, err),
        other => fail(err, &format!("unknown command {other}")),
    }
}

/// `status`: process and hook state of the selected profile.
fn cmd_status(
    control: &DcsControl,
    profile: &Profile,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    run_op(args, || control.status(profile), out, err)
}

/// Parse an optional `--after-seq` nonnegative integer.
fn opt_after_seq(args: &Args) -> Result<Option<u64>, ControlError> {
    match args.get("after_seq") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match value.as_i64() {
            Some(seq) if seq >= 0 => Ok(Some(seq as u64)),
            _ => Err(ControlError::Control(
                "after-seq must be a nonnegative integer".to_owned(),
            )),
        },
    }
}

/// `events`: recorded hook events newer than `--after-seq`.
fn cmd_events(
    control: &DcsControl,
    profile: &Profile,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    run_op(
        args,
        || {
            let after_seq = opt_after_seq(args)?;
            control.events(profile, after_seq)
        },
        out,
        err,
    )
}

/// `wait`: wait for any named hook event newer than `--after-seq`.
fn cmd_wait(
    control: &DcsControl,
    profile: &Profile,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    run_op(
        args,
        || {
            let after_seq = opt_after_seq(args)?;
            let until: Vec<String> = args
                .get("events")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            control.wait(profile, &until, after_seq, args.timeout())
        },
        out,
        err,
    )
}

/// `ps`: every running DCS process, or Python's fixed line when none are.
fn cmd_ps(control: &DcsControl, args: &Args, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    run_op(
        args,
        || {
            let list = control.processes()?;
            Ok(if list.is_empty() {
                json!("no DCS_server.exe processes running")
            } else {
                Value::Array(list)
            })
        },
        out,
        err,
    )
}

/// `start`: cold-start the selected profile.
fn cmd_start(
    control: &DcsControl,
    profile: &Profile,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    run_op(args, || control.start(profile), out, err)
}

/// `stop`: graceful shutdown with a fallback kill.
fn cmd_stop(
    control: &DcsControl,
    profile: &Profile,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    run_op(
        args,
        || control.stop(profile, args.flag("force"), args.timeout()),
        out,
        err,
    )
}

/// `restart`: the stop message is printed first, then the restart result, whose
/// own `message` is the start line.
fn cmd_restart(
    control: &DcsControl,
    profile: &Profile,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    match control.restart(profile, args.flag("force"), args.timeout()) {
        Err(e) => fail(err, &e.to_string()),
        Ok(result) => {
            let stop = result
                .get("stop")
                .and_then(|stop| stop.get("message"))
                .unwrap_or(&result);
            emit(out, stop, args.json());
            emit(out, message_of(&result), args.json());
            0
        }
    }
}

/// `kill`: force-terminate the server process.
fn cmd_kill(
    control: &DcsControl,
    profile: &Profile,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    run_op(
        args,
        || control.stop(profile, true, args.timeout()),
        out,
        err,
    )
}

/// `pause`: pause the running mission.
fn cmd_pause(
    control: &DcsControl,
    profile: &Profile,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    run_op(args, || control.set_pause(profile, true), out, err)
}

/// `unpause`: resume the running mission.
fn cmd_unpause(
    control: &DcsControl,
    profile: &Profile,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    run_op(args, || control.set_pause(profile, false), out, err)
}

/// `players`: list the connected players.
fn cmd_players(
    control: &DcsControl,
    profile: &Profile,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    run_op(
        args,
        || control.call(profile, "players.list", None),
        out,
        err,
    )
}

/// `kick`: remove a numeric player ID from a dedicated server.
fn cmd_kickplayer(
    control: &DcsControl,
    profile: &Profile,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    run_op(
        args,
        || control.kick(profile, args.int("id"), &args.string("message")),
        out,
        err,
    )
}

/// `chat`: broadcast a message to everyone.
fn cmd_chat(
    control: &DcsControl,
    profile: &Profile,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    run_op(
        args,
        || {
            control.call(
                profile,
                "chat.send",
                Some(&pyfmt::object(vec![
                    ("message".to_owned(), json!(args.string("message"))),
                    ("all".to_owned(), json!(true)),
                ])),
            )
        },
        out,
        err,
    )
}

/// Print matching log evidence; exit 0 only when `matched` is truthy, so a
/// timeout without a match exits 1.
fn cmd_wait_log(
    control: &DcsControl,
    profile: &Profile,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let result = control.wait_log(
        profile,
        &args.string("pattern"),
        args.timeout(),
        &args.string("file"),
        args.int("context"),
        args.flag("from_end"),
    );
    match result {
        Err(e) => fail(err, &e.to_string()),
        Ok(result) => {
            emit(out, &result, args.json());
            if client::truthy(result.get("matched")) {
                0
            } else {
                1
            }
        }
    }
}

/// Manage a persistent, reversible test installation. Destination/source pairs
/// split on the first `=`; a missing `=`, an empty source, or a repeated
/// destination is refused before anything is touched.
fn cmd_hooks(
    control: &DcsControl,
    profile: &Profile,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    if args.command.get(1).copied() == Some("restore") {
        return run_op(args, || control.hooks_restore(profile), out, err);
    }
    let mut files: Vec<(String, String)> = Vec::new();
    let pairs = args.get("files").and_then(Value::as_array).into_iter();
    for pair in pairs.flatten() {
        let text = pair.as_str().unwrap_or_default();
        let Some((destination, source)) = text.split_once('=') else {
            return fail(err, "files must be unique DESTINATION=SOURCE pairs");
        };
        if source.is_empty() || files.iter().any(|(known, _)| known == destination) {
            return fail(err, "files must be unique DESTINATION=SOURCE pairs");
        }
        files.push((destination.to_owned(), source.to_owned()));
    }
    run_op(args, || control.hooks_install(profile, &files), out, err)
}

/// Route client/slot/capture commands through the shared control layer.
fn cmd_harness(
    control: &DcsControl,
    profile: &Profile,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    match args.command.first().copied().unwrap_or("") {
        "client-join" => run_op(
            args,
            || {
                control.client_join(
                    profile,
                    &args.string("host"),
                    &json!(args.int("port")),
                    &args.string("password"),
                    args.timeout(),
                )
            },
            out,
            err,
        ),
        "client-leave" => run_op(
            args,
            || control.client_leave(profile, args.timeout()),
            out,
            err,
        ),
        "force-slot" => {
            // Python sends `player` as an int when it is all decimal digits, so
            // a numeric ID reaches the hook as a number and a name as a string.
            let player = args.string("player");
            let numeric = !player.is_empty() && player.bytes().all(|b| b.is_ascii_digit());
            let player = match player.parse::<i64>() {
                Ok(value) if numeric => json!(value),
                _ => json!(player),
            };
            let slot = args.string("slot");
            run_op(
                args,
                || control.force_slot(profile, &player, &json!(slot), &json!(args.int("side"))),
                out,
                err,
            )
        }
        "start-mission" => run_op(
            args,
            || control.start_mission(profile, args.timeout(), &json!(args.int("role_row"))),
            out,
            err,
        ),
        _ => run_op(
            args,
            || {
                control.screenshot_with(
                    profile,
                    &args.string("path"),
                    args.flag("focus"),
                    &args.string("method"),
                    args.flag("restore"),
                )
            },
            out,
            err,
        ),
    }
}

/// `record`: `start`, `stop`, or `output (--seconds N | --until EVENT)`.
fn cmd_record(
    control: &DcsControl,
    profile: &Profile,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let sub = args.command.get(1).copied().unwrap_or("");
    match sub {
        "start" => run_op(
            args,
            || {
                let fps = u32::try_from(args.int("fps")).map_err(|_| {
                    ControlError::Control("fps must be a positive integer".to_owned())
                })?;
                let max_seconds = u32::try_from(args.int("max_seconds")).map_err(|_| {
                    ControlError::Control("max-seconds must be a positive integer".to_owned())
                })?;
                control.record_start(
                    profile,
                    &args.string("output"),
                    fps,
                    max_seconds,
                    args.flag("restore"),
                )
            },
            out,
            err,
        ),
        "stop" => run_op(
            args,
            || {
                let id = args.get("id").and_then(Value::as_str);
                control.record_stop(profile, id)
            },
            out,
            err,
        ),
        _ => run_op(
            args,
            || {
                let fps = u32::try_from(args.int("fps")).map_err(|_| {
                    ControlError::Control("fps must be a positive integer".to_owned())
                })?;
                let max_seconds = u32::try_from(args.int("max_seconds")).map_err(|_| {
                    ControlError::Control("max-seconds must be a positive integer".to_owned())
                })?;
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
                control.record(
                    profile,
                    &args.string("output"),
                    seconds,
                    &until,
                    args.timeout(),
                    fps,
                    max_seconds,
                    args.flag("restore"),
                )
            },
            out,
            err,
        ),
    }
}

/// Convert CLI triples to world vectors and route camera operations.
fn cmd_camera(
    control: &DcsControl,
    profile: &Profile,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let action = args.command.get(1).copied().unwrap_or("");
    let pose = CameraArgs {
        position: triple_object(args, "pos"),
        target: triple_object(args, "target"),
        forward: triple_object(args, "forward"),
        zoom: if action == "move" {
            args.get("zoom").cloned()
        } else {
            None
        },
        zoom_steps: args.get("zoom_steps").cloned(),
        view: args.get("name").cloned(),
        unit: args.get("unit").cloned(),
        yaw: args.get("yaw").cloned(),
        pitch: args.get("pitch").cloned(),
        distance: args.get("distance").cloned(),
    };
    run_op(args, || control.camera(profile, action, &pose), out, err)
}

/// `time-scale get|set FACTOR|reset`: read or change the single-player time multiplier.
fn cmd_time_scale(
    control: &DcsControl,
    profile: &Profile,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let factor = match args.command.get(1).copied().unwrap_or("") {
        "set" => Some(args.float("factor")),
        "reset" => Some(1.0),
        _ => None,
    };
    run_op(args, || control.time_scale(profile, factor), out, err)
}

/// Python's `dict(zip(("x", "y", "z"), values))` for one `nargs=3` option, in
/// key order, or `None` when the option was not given.
fn triple_object(args: &Args, dest: &str) -> Option<Value> {
    let values = args.triple(dest);
    if values.len() != 3 {
        return None;
    }
    Some(pyfmt::object(vec![
        ("x".to_owned(), json!(values[0])),
        ("y".to_owned(), json!(values[1])),
        ("z".to_owned(), json!(values[2])),
    ]))
}

/// Read a JSON steps array and run it with automatic cleanup and a report;
/// exit 0 only when the report's `success` is true.
fn cmd_scenario(
    control: &DcsControl,
    _profile: &Profile,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let text = match pyfmt::read_text_py(Path::new(&args.string("spec"))) {
        Ok(text) => text,
        Err(e) => return fail(err, &e.to_string()),
    };
    let steps: Value = match serde_json::from_str(&text) {
        Ok(steps) => steps,
        Err(e) => return fail(err, &e.to_string()),
    };
    match scenario::run(control, &steps, &args.string("summary")) {
        Ok(result) => {
            emit(out, &result, args.json());
            if client::truthy(result.get("success")) {
                0
            } else {
                1
            }
        }
        Err(e) => fail(err, &e.to_string()),
    }
}

/// `trial`: inject Lua steps against a mission on a server profile and report
/// the run. The result has no `message` key, so it prints as indented JSON
/// with and without `--json`; a `stop` path that leaves DCS running is in its
/// `notes`, and an infrastructure failure is the usual one line with exit 1.
fn cmd_trial(
    control: &DcsControl,
    profile: &Profile,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let taken = |key: &str, default: Value| args.get(key).cloned().unwrap_or(default);
    let mut given = Map::new();
    given.insert("mission".to_owned(), json!(args.string("mission")));
    given.insert("steps".to_owned(), taken("steps", Value::Array(Vec::new())));
    given.insert(
        "seconds".to_owned(),
        taken("seconds", json!(trial::DEFAULT_SECONDS)),
    );
    if let Some(name) = args.opt_string("until_event") {
        given.insert("until_event".to_owned(), json!(name));
    }
    given.insert(
        "until_grace".to_owned(),
        taken("until_grace", json!(trial::DEFAULT_UNTIL_GRACE)),
    );
    given.insert(
        "event_pattern".to_owned(),
        taken("event_pattern", json!(trial::DEFAULT_EVENT_PATTERN)),
    );
    given.insert("stop_on_error".to_owned(), json!(!args.flag("keep_going")));
    given.insert("stop".to_owned(), json!(args.flag("stop")));
    given.insert("timeout".to_owned(), json!(args.timeout()));
    run_op(
        args,
        || trial::run(control, profile, &trial::options_from_args(&given)?),
        out,
        err,
    )
}

/// Install / remove the in-DCS hook, and check that it answers. Paths print as
/// Python's `str(Path)`.
fn cmd_hook(
    control: &DcsControl,
    profile: &Profile,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    match args.command.get(1).copied().unwrap_or("") {
        "install" => match hookinstall::install(&control.config, profile) {
            Ok(result) => {
                emit(
                    out,
                    &pyfmt::object(vec![
                        (
                            "installed".to_owned(),
                            json!(result.hook_path.display().to_string()),
                        ),
                        (
                            "config".to_owned(),
                            json!(result.config_path.display().to_string()),
                        ),
                        (
                            "note".to_owned(),
                            json!("restart this DCS profile for the hook to load"),
                        ),
                    ]),
                    args.json(),
                );
                0
            }
            Err(e) => fail(err, &e.to_string()),
        },
        "uninstall" => match hookinstall::uninstall(profile) {
            Ok(removed) => {
                let paths: Vec<Value> = removed
                    .iter()
                    .map(|path| json!(path.display().to_string()))
                    .collect();
                emit(
                    out,
                    &pyfmt::object(vec![(
                        "removed".to_owned(),
                        if paths.is_empty() {
                            json!("nothing to remove")
                        } else {
                            Value::Array(paths)
                        },
                    )]),
                    args.json(),
                );
                0
            }
            Err(e) => fail(err, &e.to_string()),
        },
        "ping" => {
            let ok = client::probe(&profile.host, profile.port, &profile.token, PROBE_TIMEOUT);
            emit(
                out,
                &json!(format!(
                    "{} ({}:{})",
                    if ok { "ok" } else { "no response" },
                    profile.host,
                    profile.port
                )),
                args.json(),
            );
            if ok {
                0
            } else {
                1
            }
        }
        _ => fail(err, "unknown hook subcommand"),
    }
}

/// The `--params` / `--params-file` value as the hook request's args object.
///
/// `Ok(None)` when neither option was given: [`client::payload`] writes that as
/// `{}` on the wire, which is what the hook's no-argument verbs expect. A
/// leading UTF-8 BOM is stripped because PowerShell 5's `Set-Content` writes
/// one, and it breaks the JSON parse. The text must be a JSON object: it
/// becomes the request's `args`, so an array or a scalar has no meaning.
fn params_of(args: &Args) -> Result<Option<Value>, String> {
    let text = match args.opt_string("params_file") {
        Some(path) => match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) => return Err(format!("cannot read params file {path}: {e}")),
        },
        None => match args.opt_string("params") {
            Some(text) => text,
            None => return Ok(None),
        },
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    match serde_json::from_str::<Value>(text) {
        Ok(value @ Value::Object(_)) => Ok(Some(value)),
        Ok(_) => Err("params must be a JSON object".to_owned()),
        Err(e) => Err(format!("params are not valid JSON: {e}")),
    }
}

/// `call`: send one raw hook request and print the hook's result as-is.
///
/// The result goes through [`emit`] untouched rather than through [`run_op`],
/// so it keeps every key the hook sent: a `lua.exec` reply keeps its `json`
/// string (the Lua return values, JSON-encoded) for the caller to decode, and a
/// `message` key is not lifted out. `--json` prints the whole object.
///
/// `--timeout` is the seconds of that one request (default 5). It is validated
/// here, as the polling flows validate theirs, so a bad value is this parser's
/// usage error with exit 2 and never reaches the socket. Hook failures -
/// unreachable, timeout, an error reply - are the usual one line with exit 1.
fn cmd_call(
    control: &DcsControl,
    profile: &Profile,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let seconds = args.timeout();
    if !seconds.is_finite() || seconds <= 0.0 {
        return usage_error(
            &call_parser(),
            err,
            "argument --timeout: timeout must be a finite positive number of seconds",
        );
    }
    let params = match params_of(args) {
        Ok(params) => params,
        Err(text) => return fail(err, &text),
    };
    match control.call_with_timeout(profile, &args.string("method"), params.as_ref(), seconds) {
        Ok(result) => {
            emit(out, &result, args.json());
            0
        }
        Err(e) => fail(err, &e.to_string()),
    }
}

/// `profiles`: every configured profile, without the hook token.
fn cmd_profiles(
    control: &DcsControl,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    run_op(args, || Ok(Value::Array(control.profiles()?)), out, err)
}

/// `mission`: list management, live mission control, and temporary edits.
fn cmd_mission(
    control: &DcsControl,
    profile: &Profile,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let command = args.command.get(1).copied().unwrap_or("");
    if command == "restore" {
        return run_op(args, || control.mission_list_restore(profile), out, err);
    }
    let path = args.opt_string("path");
    let index = args.get("index").and_then(Value::as_i64);
    if args.flag("temporary") {
        return run_op(
            args,
            || control.mission_list_edit(profile, command, path.as_deref(), index),
            out,
            err,
        );
    }
    let restart = command == "load" && args.flag("restart");
    run_op(
        args,
        || {
            control.mission_opts(
                profile,
                command,
                path.as_deref(),
                index,
                args.timeout(),
                restart,
            )
        },
        out,
        err,
    )
}

/// Python's text-mode stream on Windows: every `\n` written becomes `\r\n`,
/// which is how Python writes its help, usage, and result output.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::HookError;
    use crate::control::tests::{running_row, slashes, Rig};
    use crate::testutil::{temp_dir, TempDir};
    use std::cell::RefCell;
    use std::fs;
    use std::time::Duration;

    /// A temp tree with a `config.toml` holding a `server` and a `client`
    /// profile (as `tests/test_control.py`'s `setUp`), both exes present so a
    /// start reaches the fake spawn.
    fn setup(label: &str) -> (TempDir, String) {
        let tmp = temp_dir(label);
        let dir = tmp.0.clone();
        fs::create_dir_all(dir.join("install/bin")).unwrap();
        fs::write(dir.join("install/bin/DCS_server.exe"), b"DCS").unwrap();
        fs::create_dir_all(dir.join("client")).unwrap();
        fs::write(dir.join("client/DCS.exe"), b"DCS").unwrap();
        let config = dir.join("config.toml");
        fs::write(
            &config,
            format!(
                "default_profile = \"server\"\n\n[dcs]\ninstall = \"{install}\"\nsaved_games = \"{saved}\"\n\
                 launch_args = [\"--norender\"]\n\n[hook]\ntoken = \"secret-test-token\"\n\n\
                 [profiles.server]\nwritedir = \"DCS.Test\"\n\n[profiles.client]\nkind = \"client\"\n\
                 writedir = \"DCS\"\nexe = \"{exe}\"\n",
                install = slashes(&dir.join("install")),
                saved = slashes(&dir),
                exe = slashes(&dir.join("client/DCS.exe")),
            ),
        )
        .unwrap();
        let path = config.display().to_string();
        (tmp, path)
    }

    /// The parts of a rig a test inspects after `run` has taken its control.
    struct Seen {
        hook: std::sync::Arc<crate::control::tests::HookState>,
        host: std::sync::Arc<crate::control::tests::HostState>,
        clock: std::sync::Arc<crate::control::tests::ClockState>,
        capture: std::sync::Arc<crate::control::tests::CaptureState>,
    }

    /// Run the CLI on a fake-backed control built from `config`, with `lists`
    /// as the process listings, after `script` prepares the hook.
    fn cli(
        config: &str,
        lists: Vec<String>,
        script: impl FnOnce(&crate::control::tests::HookState),
        argv: &[&str],
    ) -> (i32, String, String, Seen) {
        let loaded = Config::load(Some(config)).unwrap();
        let rig = Rig::new(loaded, lists);
        script(&rig.hook);
        let seen = Seen {
            hook: rig.hook.clone(),
            host: rig.host.clone(),
            clock: rig.clock.clone(),
            capture: rig.capture.clone(),
        };
        let slot = RefCell::new(Some(rig.control));
        let mut full = vec!["-c".to_owned(), config.to_owned()];
        full.extend(argv.iter().map(|a| a.to_string()));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(
            &full,
            &|_| slot.borrow_mut().take().expect("one control per run"),
            &mut out,
            &mut err,
        );
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
            seen,
        )
    }

    /// Parse only, for the routing tests that need no command run.
    fn parsed(argv: &[&str]) -> Args {
        let argv: Vec<String> = argv.iter().map(|a| a.to_string()).collect();
        let mut args = Args::default();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        match parse(&root_parser(), &argv, &mut args, &mut out, &mut err) {
            ControlFlow::Continue(extras) => assert!(extras.is_empty(), "extras: {extras:?}"),
            ControlFlow::Break(code) => {
                panic!("parse exited {code}: {}", String::from_utf8_lossy(&err))
            }
        }
        args
    }

    #[test]
    fn test_cli_retains_json_message_output() {
        let (_tmp, config) = setup("cli-json-message");
        let (code, out, _, _) = cli(&config, vec![], |_| {}, &["--json", "start"]);
        assert_eq!(code, 0);
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap(),
            json!("started server (DCS.Test) as PID 77")
        );
    }

    #[test]
    fn test_cli_leave_routes_profile_and_timeout() {
        let (_tmp, config) = setup("cli-leave");
        let (code, _, err, seen) = cli(
            &config,
            vec![],
            |hook| {
                *hook.sticky.borrow_mut() = Some(Err(HookError::Unreachable {
                    host: "127.0.0.1".to_owned(),
                    port: 7790,
                    reason: "offline".to_owned(),
                }))
            },
            &["-p", "client", "client-leave", "--timeout", "3"],
        );
        assert_eq!(code, 1, "{err}");
        // The leave polled the client profile's hook until its own 3 s
        // deadline, not the 45 s default.
        assert!(seen.hook.calls().iter().all(|call| call.port == 7790));
        let now = seen.clock.now();
        assert!((3.0..4.0).contains(&now), "deadline reached at {now}");
    }

    #[test]
    fn test_cli_wait_timeout_accepts_either_flag_position() {
        assert_eq!(
            parsed(&["--timeout", "2", "wait-log", "ready"]).timeout(),
            2.0
        );
        assert_eq!(
            parsed(&["wait-log", "ready", "--timeout", "3"]).timeout(),
            3.0
        );
        assert_eq!(parsed(&["wait-log", "ready"]).timeout(), 45.0);
        assert_eq!(
            parsed(&["--timeout", "9", "wait-log", "ready", "--timeout", "3"]).timeout(),
            3.0
        );
    }

    #[test]
    fn test_time_scale_cli_routes_get_set_reset_and_help() {
        let (_tmp, config) = setup("cli-time-scale");
        for (argv, cmd, args) in [
            (&["-p", "client", "time-scale", "get"][..], "time.get", None),
            (
                &["-p", "client", "time-scale", "set", "4"][..],
                "time.set",
                Some(json!({"factor": 4.0})),
            ),
            (
                &["-p", "client", "time-scale", "set", "0.25"][..],
                "time.set",
                Some(json!({"factor": 0.25})),
            ),
            (
                &["-p", "client", "time-scale", "reset"][..],
                "time.set",
                Some(json!({"factor": 1.0})),
            ),
        ] {
            let (code, _, err, seen) = cli(
                &config,
                vec![],
                |hook| hook.always(json!({"time_scale": 1})),
                argv,
            );
            assert_eq!(code, 0, "{err}");
            let calls = seen.hook.calls();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].cmd, cmd);
            assert_eq!(calls[0].args, args);
        }
        // A server profile and a non-positive factor are refused before the hook.
        for argv in [
            &["time-scale", "get"][..],
            &["-p", "client", "time-scale", "set", "0"][..],
            &["-p", "client", "time-scale", "set", "-2"][..],
        ] {
            let (code, _, err, seen) = cli(&config, vec![], |hook| hook.always(json!({})), argv);
            assert_eq!(code, 1, "{argv:?}: {err}");
            assert!(seen.hook.calls().is_empty(), "{argv:?}");
        }
        // `set` needs a numeric factor.
        let (code, _, _, _) = cli(&config, vec![], |_| {}, &["time-scale", "set", "fast"]);
        assert_eq!(code, 2);
        for (argv, help) in [
            (&["time-scale", "--help"][..], HELP_TIME_SCALE),
            (&["time-scale", "get", "--help"][..], HELP_TIME_SCALE_GET),
            (&["time-scale", "set", "--help"][..], HELP_TIME_SCALE_SET),
            (
                &["time-scale", "reset", "--help"][..],
                HELP_TIME_SCALE_RESET,
            ),
        ] {
            let (code, out, _, _) = cli(&config, vec![], |_| {}, argv);
            assert_eq!(code, 0);
            assert_eq!(
                out.replace("\r\n", "\n"),
                format!(
                    "{help}  --restore             restore a minimized client without focusing\n"
                )
            );
        }
        let (_, out, _, _) = cli(&config, vec![], |_| {}, &["--help"]);
        assert!(out.contains("    time-scale          client: read, set or reset"));
    }

    #[test]
    fn test_camera_cli_routes_triples_and_screenshot_focus() {
        let (_tmp, config) = setup("cli-camera");
        let argv = [
            "camera",
            "set",
            "--pos",
            "0",
            "0",
            "0",
            "--forward",
            "1",
            "0",
            "0",
            "--zoom",
            "0",
        ];
        assert_eq!(cli(&config, vec![], |_| {}, &argv).0, 2);
        for option in ["--target", "--forward"] {
            let argv = [
                "-p", "client", "camera", "set", "--pos", "10", "20", "30", option, "1", "0", "0",
            ];
            let (code, _, err, seen) = cli(&config, vec![], |hook| hook.always(json!({})), &argv);
            assert_eq!(code, 0, "{err}");
            let calls = seen.hook.calls();
            let args = calls[0].args.clone().unwrap();
            assert_eq!(args["position"], json!({"x": 10.0, "y": 20.0, "z": 30.0}));
            assert_eq!(args[&option[2..]], json!({"x": 1.0, "y": 0.0, "z": 0.0}));
        }
        for action in ["get", "release"] {
            let (code, _, err, seen) = cli(
                &config,
                vec![],
                |hook| hook.always(json!({})),
                &["-p", "client", "camera", action],
            );
            assert_eq!(code, 0, "{err}");
            assert!(seen.hook.calls()[0].cmd.starts_with("camera."));
        }
        for (argv, expected_cmd) in [
            (
                &[
                    "-p", "client", "camera", "view", "external", "--unit", "Wing-1",
                ][..],
                "camera.view",
            ),
            (
                &[
                    "-p", "client", "camera", "move", "--yaw", "45", "--zoom", "-2",
                ][..],
                "camera.move",
            ),
        ] {
            let (code, _, err, seen) = cli(&config, vec![], |hook| hook.always(json!({})), argv);
            assert_eq!(code, 0, "{err}");
            assert_eq!(seen.hook.calls()[0].cmd, expected_cmd);
        }
        let loaded = Config::load(Some(&config)).unwrap();
        let client = loaded.profile(Some("client")).unwrap();
        for (flag, focus) in [(None, false), (Some("--focus"), true)] {
            let shot = _tmp
                .0
                .join(format!("test-{focus}.png"))
                .display()
                .to_string();
            let mut argv = vec![
                "-p",
                "client",
                "screenshot",
                "--method",
                "desktop",
                shot.as_str(),
            ];
            argv.extend(flag);
            let lists = vec![format!("[{}]", running_row(&client))];
            let (code, _, err, seen) = cli(&config, lists, |_| {}, &argv);
            assert_eq!(code, 0, "{err}");
            assert_eq!(seen.capture.focus(), vec![focus]);
        }
        for argv in [
            &["camera", "set", "--pos", "1", "2", "3"][..],
            &[
                "camera",
                "set",
                "--pos",
                "1",
                "2",
                "3",
                "--target",
                "0",
                "0",
                "0",
                "--forward",
                "1",
                "0",
                "0",
            ][..],
        ] {
            assert_eq!(cli(&config, vec![], |_| {}, argv).0, 2);
        }
    }

    #[test]
    fn test_client_mission_list_never_edits_server_settings() {
        let (tmp, config) = setup("cli-client-list");
        let (code, _, err, _) = cli(
            &config,
            vec![],
            |_| {},
            &["-p", "client", "mission", "list"],
        );
        assert_eq!(code, 1);
        assert!(err.contains("server-only"), "{err}");
        assert!(!tmp.0.join("DCS/Config/serverSettings.lua").exists());
    }

    #[test]
    fn test_client_mission_load_uses_startup_and_preserves_profile() {
        let (tmp, config) = setup("cli-client-load");
        let mission = tmp.0.join("test.miz");
        fs::write(&mission, b"fixture").unwrap();
        let mission = mission.display().to_string();
        let (code, _, err, seen) = cli(
            &config,
            vec![],
            |_| {},
            &[
                "-p",
                "client",
                "--timeout",
                "5",
                "mission",
                "load",
                &mission,
            ],
        );
        assert_eq!(code, 0, "{err}");
        let spawns = seen.host.spawns();
        assert_eq!(spawns.len(), 1);
        let args = &spawns[0].1;
        let at = args
            .iter()
            .position(|a| a == "--mission")
            .expect("--mission");
        assert_eq!(args[at + 1], mission);
        let loaded = Config::load(Some(&config)).unwrap();
        assert!(loaded
            .profile(Some("client"))
            .unwrap()
            .launch_args
            .is_empty());
    }

    #[test]
    fn test_cli_stdout_redacts_resolved_password_on_failure() {
        let (tmp, config) = setup("cli-redact");
        let spec = tmp.0.join("spec.json");
        fs::write(
            &spec,
            r#"[{"profile": "client", "operation": "client_join", "args": {"host": "localhost", "password_env": "DCSCTL_CLI_TEST_PASSWORD"}}]"#,
        )
        .unwrap();
        std::env::set_var("DCSCTL_CLI_TEST_PASSWORD", "secret-value");
        let summary = tmp.0.join("summary.json").display().to_string();
        let (code, out, _, _) = cli(
            &config,
            vec![],
            |hook| {
                *hook.sticky.borrow_mut() = Some(Err(HookError::Hook {
                    message: "rejected secret-value".to_owned(),
                }))
            },
            &[
                "--json",
                "scenario",
                &spec.display().to_string(),
                "--summary",
                &summary,
            ],
        );
        std::env::remove_var("DCSCTL_CLI_TEST_PASSWORD");
        assert_eq!(code, 1);
        assert!(!out.contains("secret-value"), "{out}");
        assert!(out.contains("[redacted]"), "{out}");
    }

    #[test]
    fn ps_prints_rows_or_the_fixed_line() {
        let (_tmp, config) = setup("cli-ps");
        let (code, out, _, _) = cli(&config, vec![], |_| {}, &["ps"]);
        assert_eq!(
            (code, out.as_str()),
            (0, "no DCS_server.exe processes running\r\n")
        );
        let loaded = Config::load(Some(&config)).unwrap();
        let server = loaded.profile(Some("server")).unwrap();
        let lists = vec![format!("[{}]", running_row(&server))];
        let (code, out, _, _) = cli(&config, lists, |_| {}, &["ps"]);
        assert_eq!(code, 0);
        let rows: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(rows[0]["pid"], json!(42));
    }

    #[test]
    fn restart_prints_stop_then_start() {
        let (_tmp, config) = setup("cli-restart");
        let (code, out, err, _) = cli(&config, vec![], |_| {}, &["restart", "--force"]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(
            out,
            "server is not running\r\nstarted server (DCS.Test) as PID 77\r\n"
        );
    }

    #[test]
    fn output_translates_newlines_like_python() {
        let mut bytes = Vec::new();
        Crlf(&mut bytes).write_all(b"a\nb\n").unwrap();
        assert_eq!(bytes, b"a\r\nb\r\n");
        let (_tmp, config) = setup("cli-crlf");
        let (_, out, _, _) = cli(&config, vec![], |_| {}, &["--json", "profiles"]);
        assert!(out.ends_with("]\r\n") && !out.replace("\r\n", "").contains('\n'));
    }

    #[test]
    fn force_slot_sends_ascii_digits_as_an_id() {
        let (_tmp, config) = setup("cli-force-slot");
        for (player, sent) in [
            ("12", json!(12)),
            ("007", json!(7)),
            ("12a", json!("12a")),
            ("-1", json!("-1")),
        ] {
            let (code, _, err, seen) = cli(
                &config,
                vec![],
                |hook| hook.always(json!({"moved": true})),
                &["force-slot", player, "101"],
            );
            assert_eq!(code, 0, "{player}: {err}");
            assert_eq!(seen.hook.calls()[0].args.as_ref().unwrap()["player"], sent);
        }
    }

    #[test]
    fn usage_errors_exit_2_with_the_parser_usage() {
        let (_tmp, config) = setup("cli-usage");
        let (code, out, err, _) = cli(&config, vec![], |_| {}, &["wait-log", "x", "--f", "1"]);
        assert_eq!((code, out.as_str()), (2, ""));
        assert!(err.ends_with(
            "dcsctl wait-log: error: ambiguous option: --f could match --file, --from-end\r\n"
        ));
        let (code, out, _, _) = cli(&config, vec![], |_| {}, &["--version"]);
        assert_eq!((code, out.as_str()), (0, "dcsctl 0.3.2\r\n"));
    }

    #[test]
    fn call_with_no_params_sends_no_args_and_prints_the_result() {
        let (_tmp, config) = setup("call-no-params");
        for (argv, want) in [
            (vec!["call", "ping"], "pong\r\n"),
            (vec!["--json", "call", "ping"], "\"pong\"\r\n"),
        ] {
            let (code, out, err, seen) =
                cli(&config, vec![], |hook| hook.always(json!("pong")), &argv);
            assert_eq!((code, out.as_str()), (0, want), "{argv:?}: {err}");
            let calls = seen.hook.calls();
            assert_eq!(calls.len(), 1, "{argv:?}");
            assert_eq!(calls[0].cmd, "ping");
            // Neither params option: Python's `args=None`, which becomes `{}`
            // on the wire, and the 5 s hook-call default timeout.
            assert_eq!(calls[0].args, None);
            assert_eq!(calls[0].timeout, Duration::from_secs(5));
        }
    }

    #[test]
    fn call_sends_its_params_object() {
        let (_tmp, config) = setup("call-params");
        let (code, _, err, seen) = cli(
            &config,
            vec![],
            |hook| hook.always(json!({"state": "mission", "json": "[1]"})),
            &["call", "lua.exec", "--params", "{\"code\":\"return 1\"}"],
        );
        assert_eq!(code, 0, "{err}");
        let calls = seen.hook.calls();
        assert_eq!(calls[0].cmd, "lua.exec");
        assert_eq!(calls[0].args, Some(json!({"code": "return 1"})));
    }

    #[test]
    fn call_reads_a_params_file_with_and_without_a_bom() {
        let (tmp, config) = setup("call-params-file");
        let text = "{\"code\":\"return 2\"}";
        let plain = tmp.0.join("plain.json");
        fs::write(&plain, text).unwrap();
        let mut bommed = vec![0xef, 0xbb, 0xbf];
        bommed.extend(text.as_bytes());
        let bom = tmp.0.join("bom.json");
        fs::write(&bom, bommed).unwrap();
        for file in [&plain, &bom] {
            let (code, out, err, seen) = cli(
                &config,
                vec![],
                |hook| hook.always(json!({"json": "[2]"})),
                &[
                    "call",
                    "lua.exec",
                    "--params-file",
                    &file.display().to_string(),
                ],
            );
            assert_eq!(code, 0, "{}: {err}", file.display());
            // The result is emitted as the hook sent it: the `json` string is
            // the caller's to decode, not dcsctl's.
            assert_eq!(
                serde_json::from_str::<Value>(&out).unwrap(),
                json!({"json": "[2]"})
            );
            assert_eq!(seen.hook.calls()[0].args, Some(json!({"code": "return 2"})));
        }
    }

    #[test]
    fn call_refuses_both_params_options() {
        let (_tmp, config) = setup("call-both-params");
        let (code, out, err, seen) = cli(
            &config,
            vec![],
            |hook| hook.always(json!("pong")),
            &[
                "call",
                "ping",
                "--params",
                "{}",
                "--params-file",
                "unused.json",
            ],
        );
        assert_eq!((code, out.as_str()), (2, ""));
        assert!(
            err.starts_with(
                "usage: dcsctl call [-h] [--params PARAMS | --params-file PARAMS_FILE]\r\n"
            ),
            "{err}"
        );
        assert!(
            err.ends_with("dcsctl call: error: argument --params-file: not allowed with argument --params\r\n"),
            "{err}"
        );
        assert!(
            seen.hook.calls().is_empty(),
            "usage error precedes the request"
        );
    }

    #[test]
    fn call_reports_params_that_are_not_a_json_object() {
        let (tmp, config) = setup("call-bad-params");
        let array = tmp.0.join("array.json");
        fs::write(&array, "[1, 2]").unwrap();
        let array_path = array.display().to_string();
        let missing = tmp.0.join("missing.json");
        let missing_path = missing.display().to_string();
        for (argv, want) in [
            (
                vec!["call", "lua.exec", "--params", "{code:"],
                "dcsctl: params are not valid JSON: ",
            ),
            (
                vec!["call", "lua.exec", "--params", "[1, 2]"],
                "dcsctl: params must be a JSON object\r\n",
            ),
            (
                vec!["call", "lua.exec", "--params", "\"code\""],
                "dcsctl: params must be a JSON object\r\n",
            ),
            (
                vec!["call", "lua.exec", "--params-file", array_path.as_str()],
                "dcsctl: params must be a JSON object\r\n",
            ),
        ] {
            let (code, out, err, seen) =
                cli(&config, vec![], |hook| hook.always(json!("pong")), &argv);
            assert_eq!((code, out.as_str()), (1, ""), "{argv:?}: {err}");
            assert!(err.starts_with(want), "{argv:?}: {err}");
            assert!(seen.hook.calls().is_empty(), "{argv:?} sent a request");
        }
        let (code, out, err, _) = cli(
            &config,
            vec![],
            |hook| hook.always(json!("pong")),
            &["call", "ping", "--params-file", missing_path.as_str()],
        );
        assert_eq!((code, out.as_str()), (1, ""));
        assert!(err.starts_with("dcsctl: cannot read params file "), "{err}");
        assert!(err.contains(missing_path.as_str()), "{err}");
    }

    #[test]
    fn call_checks_its_timeout_and_sends_it_to_the_hook() {
        let (_tmp, config) = setup("call-timeout");
        for value in ["0", "-1", "x", "inf", "nan"] {
            let (code, out, err, seen) = cli(
                &config,
                vec![],
                |hook| hook.always(json!("pong")),
                &["call", "ping", "--timeout", value],
            );
            assert_eq!((code, out.as_str()), (2, ""), "--timeout {value}: {err}");
            assert!(
                err.contains("argument --timeout"),
                "--timeout {value}: {err}"
            );
            assert!(
                seen.hook.calls().is_empty(),
                "--timeout {value} reached the hook"
            );
        }
        let (code, out, err, seen) = cli(
            &config,
            vec![],
            |hook| hook.always(json!("pong")),
            &["call", "ping", "--timeout", "30"],
        );
        assert_eq!((code, out.as_str()), (0, "pong\r\n"), "{err}");
        assert_eq!(seen.hook.calls()[0].timeout, Duration::from_secs(30));
    }

    #[test]
    fn call_reports_a_hook_error_as_one_line() {
        let (_tmp, config) = setup("call-hook-error");
        let (code, out, err, seen) = cli(
            &config,
            vec![],
            |hook| {
                *hook.sticky.borrow_mut() = Some(Err(HookError::Hook {
                    message: "no such method: nope.exec".to_owned(),
                }))
            },
            &["call", "nope.exec"],
        );
        assert_eq!((code, out.as_str()), (1, ""));
        assert_eq!(err, "dcsctl: no such method: nope.exec\r\n");
        assert_eq!(seen.hook.calls().len(), 1);
    }

    #[test]
    fn call_help_matches_python_and_the_root_help_lists_call() {
        let (_tmp, config) = setup("call-help");
        let (code, out, err, _) = cli(&config, vec![], |_| {}, &["call", "-h"]);
        // Streams translate `\n` to `\r\n`, as every other help test expects.
        let want = format!(
            "{HELP_CALL}  --restore             restore a minimized client without focusing\n"
        )
        .replace('\n', "\r\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, want.as_str(), ""));
        let (code, out, _, _) = cli(&config, vec![], |_| {}, &["-h"]);
        assert_eq!(code, 0);
        assert!(out.contains("hook,profiles,call,trial}"), "{out}");
        assert!(
            out.contains(
                "    call                send one raw hook request and print its result\r\n"
            ),
            "{out}"
        );
    }

    #[test]
    fn test_cli_trial_keeps_the_option_order_as_load_order() {
        let args = parsed(&[
            "trial",
            "flight.miz",
            "--script",
            "pinned.lua",
            "--code",
            "env.info('x')",
            "--script",
            "check.lua",
            "--seconds",
            "10",
            "--until-event",
            "TRIAL_DONE",
            "--until-grace",
            "2",
            "--keep-going",
            "--event-pattern",
            "MINE",
            "--stop",
        ]);
        assert_eq!(args.get("mission"), Some(&json!("flight.miz")));
        assert_eq!(
            args.get("steps"),
            Some(&json!([
                {"file": "pinned.lua"},
                {"code": "env.info('x')"},
                {"file": "check.lua"}
            ])),
            "each --script/--code is one step, in the order they appear"
        );
        assert_eq!(args.get("seconds"), Some(&json!(10)));
        assert_eq!(args.get("until_event"), Some(&json!("TRIAL_DONE")));
        assert_eq!(args.get("until_grace"), Some(&json!(2.0)));
        assert_eq!(args.get("keep_going"), Some(&json!(true)));
        assert_eq!(args.get("event_pattern"), Some(&json!("MINE")));
        assert_eq!(args.get("stop"), Some(&json!(true)));
        assert_eq!(
            args.timeout(),
            45.0,
            "--timeout is suppressed on the subparser, so the top default applies"
        );
        let bare = parsed(&["trial", "flight.miz"]);
        assert_eq!(
            bare.get("seconds"),
            Some(&json!(60)),
            "the documented default"
        );
        assert_eq!(bare.get("until_grace"), Some(&json!(5.0)));
        assert_eq!(bare.get("steps"), None, "no step was given");
    }

    #[test]
    fn test_cli_events_and_wait_route_to_hook() {
        let (_dir, config) = setup("cli-events-wait");
        let (code, out, err, seen) = cli(
            &config,
            vec![],
            |hook| {
                hook.reply(Ok(json!({ "seq": 2, "boot_id": "b1", "events": [] })));
            },
            &["events", "--after-seq", "1"],
        );
        assert_eq!(code, 0, "events stderr: {err}");
        assert!(out.contains("\r\n"), "CRLF output: {out:?}");
        let calls = seen.hook.calls();
        assert_eq!(calls[0].cmd, "events");
        assert_eq!(calls[0].args, Some(json!({ "after_seq": 1 })));

        let (code, out, err, seen) = cli(
            &config,
            vec![],
            |hook| {
                hook.reply(Ok(json!({
                    "matched": { "seq": 3, "name": "sim_pause" },
                    "seq": 3,
                    "boot_id": "b1"
                })));
            },
            &[
                "wait",
                "sim_pause",
                "sim_stop",
                "--after-seq",
                "2",
                "--timeout",
                "10",
            ],
        );
        assert_eq!(code, 0, "wait stderr: {err}");
        assert!(out.contains("sim_pause"), "stdout: {out:?}");
        let calls = seen.hook.calls();
        assert_eq!(calls[0].cmd, "wait");
        assert_eq!(
            calls[0].args,
            Some(json!({ "until": ["sim_pause", "sim_stop"], "timeout": 10.0, "after_seq": 2 }))
        );
    }

    #[test]
    fn restore_flag_routes_only_to_opted_in_commands() {
        for argv in [
            vec!["time-scale", "get", "--restore"],
            vec!["time-scale", "set", "4", "--restore"],
            vec!["time-scale", "reset", "--restore"],
            vec!["camera", "get", "--restore"],
            vec!["camera", "release", "--restore"],
            vec!["camera", "view", "free", "--restore"],
            vec!["camera", "move", "--yaw", "1", "--restore"],
            vec!["start-mission", "--restore"],
            vec!["wait", "sim_pause", "--restore"],
            vec!["call", "ping", "--restore"],
        ] {
            assert!(parsed(&argv).flag("restore"));
        }
    }

    #[test]
    fn test_cli_record_parser_routes() {
        let start = parsed(&[
            "record",
            "start",
            "out.mp4",
            "--fps",
            "24",
            "--max-seconds",
            "120",
            "--restore",
        ]);
        assert_eq!(start.command, vec!["record", "start"]);
        assert_eq!(start.string("output"), "out.mp4");
        assert_eq!(start.int("fps"), 24);
        assert_eq!(start.int("max_seconds"), 120);
        assert!(start.flag("restore"));

        let stop = parsed(&["record", "stop", "--id", "rec-1"]);
        assert_eq!(stop.command, vec!["record", "stop"]);
        assert_eq!(stop.opt_string("id").as_deref(), Some("rec-1"));

        let until = parsed(&[
            "record",
            "clip.mp4",
            "--until",
            "sim_pause",
            "--until",
            "sim_stop",
            "--timeout",
            "30",
        ]);
        assert_eq!(until.command, vec!["record"]);
        assert_eq!(until.string("output"), "clip.mp4");
        assert_eq!(until.get("until"), Some(&json!(["sim_pause", "sim_stop"])));
        assert_eq!(until.timeout(), 30.0);
    }
}
