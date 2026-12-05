# Run Cargo from the repository root with portable paths in compiler output.
# Forwards all arguments and the exit code, restoring the caller's environment.
# Usage: pwsh -File scripts/cargo.ps1 build -p dcsctl --locked --release --bins
$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
$previousFlags = $env:CARGO_ENCODED_RUSTFLAGS

if (-not $previousFlags -and $env:RUSTFLAGS) {
    throw 'Use CARGO_ENCODED_RUSTFLAGS instead of RUSTFLAGS when running this wrapper.'
}

$compilerFlags = [System.Collections.Generic.List[string]]::new()
if ($previousFlags) {
    $compilerFlags.AddRange([string[]]($previousFlags -split [char]31))
}

foreach ($mapping in @(@($projectRoot, '/src/dcsctl'), @($env:USERPROFILE, '/home/build'))) {
    if ($mapping[0]) {
        foreach ($sourcePath in (@($mapping[0], $mapping[0].Replace('\', '/')) | Select-Object -Unique)) {
            $compilerFlags.Add("--remap-path-prefix=$sourcePath=$($mapping[1])")
        }
    }
}

try {
    $env:CARGO_ENCODED_RUSTFLAGS = $compilerFlags -join [char]31
    Push-Location -LiteralPath $projectRoot
    try {
        & cargo @args
        $cargoExitCode = $LASTEXITCODE
    } finally {
        Pop-Location
    }
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS = $previousFlags
}

exit $cargoExitCode
