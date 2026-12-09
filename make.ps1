<#
.SYNOPSIS
    DblEntry build script for Windows (PowerShell equivalent of Makefile).

.DESCRIPTION
    Run: .\make.ps1 <target>
    Targets: build, build-release, build-ui, build-all, test, test-all,
             lint, fmt, fmt-check, check, run, run-release, run-ui,
             demo, docker, docker-run, bench, clean, help

.EXAMPLE
    .\make.ps1 demo
    .\make.ps1 check
    .\make.ps1 run -Port 8080
#>
param(
    [Parameter(Position = 0)]
    [string]$Target = "help",

    [int]$Port = 3001
)

$ErrorActionPreference = "Stop"
$Root = $PSScriptRoot

function Invoke-Step([string]$Name, [scriptblock]$Action) {
    Write-Host "`n--- $Name ---" -ForegroundColor Cyan
    & $Action
    if ($LASTEXITCODE -and $LASTEXITCODE -ne 0) {
        Write-Host "FAILED: $Name (exit code $LASTEXITCODE)" -ForegroundColor Red
        exit $LASTEXITCODE
    }
}

# ---------------------------------------------------------------------------
# Targets
# ---------------------------------------------------------------------------

function Target-Help {
    Write-Host ""
    Write-Host "DblEntry build script" -ForegroundColor Cyan
    Write-Host "Usage: .\make.ps1 <target> [-Port 3001]" -ForegroundColor Gray
    Write-Host ""
    Write-Host "  build            Build the Rust backend (debug)"
    Write-Host "  build-release    Build the Rust backend (release)"
    Write-Host "  build-ui         Build the web UI for production"
    Write-Host "  build-all        Build both backend and UI"
    Write-Host "  test             Run Rust tests"
    Write-Host "  test-all         Run all tests including Postgres"
    Write-Host "  tla              Run TLC model checker on specs/tla/*.tla"
    Write-Host "  tla-trace        Emit Rust execution traces and validate them with TLC"
    Write-Host "  lint             Run clippy linter"
    Write-Host "  fmt              Format Rust code"
    Write-Host "  fmt-check        Check Rust code formatting"
    Write-Host "  check            Run fmt-check + lint + test"
    Write-Host "  run              Run dblentry server (debug)"
    Write-Host "  run-release      Run dblentry server (release)"
    Write-Host "  run-ui           Start the Vite dev server"
    Write-Host "  demo             Build and run backend + UI together"
    Write-Host "  docker           Build Docker image"
    Write-Host "  docker-run       Build and run Docker container"
    Write-Host "  bench            Run benchmarks"
    Write-Host "  clean            Remove build artifacts"
    Write-Host ""
}

function Target-Build         { Invoke-Step "build"         { cargo build } }
function Target-BuildRelease  { Invoke-Step "build-release" { cargo build --release } }
function Target-BuildUi {
    Invoke-Step "build-ui" {
        Push-Location "$Root\ui"
        try { npm install; npm run build }
        finally { Pop-Location }
    }
}
function Target-BuildAll      { Target-Build; Target-BuildUi }

function Target-Test          { Invoke-Step "test"     { cargo test } }
function Target-TestAll       { Invoke-Step "test-all" { cargo test -- --include-ignored } }
function Target-Lint          { Invoke-Step "lint"     { cargo clippy --all-targets -- -D warnings } }
function Target-Fmt           { Invoke-Step "fmt"      { cargo fmt --all } }
function Target-FmtCheck      { Invoke-Step "fmt-check"{ cargo fmt --all -- --check } }
function Target-Check         { Target-FmtCheck; Target-Lint; Target-Test }

function Target-Tla {
    Invoke-Step "tla" {
        $tlaDir = Join-Path $env:TEMP "dblentry-tla"
        New-Item -ItemType Directory -Force -Path $tlaDir | Out-Null
        $jar = Join-Path $tlaDir "tla2tools.jar"
        if (-not (Test-Path $jar)) {
            curl.exe -fsSL -o $jar "https://github.com/tlaplus/tlaplus/releases/download/v1.8.0/tla2tools.jar"
            if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        }
        $specDir = Join-Path $Root "specs\tla"
        $hasJava = $null -ne (Get-Command java -ErrorAction SilentlyContinue)
        foreach ($spec in @("TransactionIsolation", "CrashSafeIdempotency")) {
            Write-Host "=== Checking $spec.tla ===" -ForegroundColor Cyan
            if ($hasJava) {
                $metaDir = Join-Path $tlaDir "meta-$spec"
                java -XX:+UseParallelGC -cp $jar tlc2.TLC -workers auto -deadlock -metadir $metaDir -config (Join-Path $specDir "$spec.cfg") (Join-Path $specDir "$spec.tla")
            } else {
                docker run --rm -v "${tlaDir}:/tla:ro" -v "${specDir}:/specs:ro" eclipse-temurin:21-jre-alpine java -XX:+UseParallelGC -cp /tla/tla2tools.jar tlc2.TLC -workers auto -deadlock -metadir "/tmp/meta-$spec" -config "/specs/$spec.cfg" "/specs/$spec.tla"
            }
            if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        }
    }
}

function Target-TlaTrace {
    Invoke-Step "tla-trace" {
        $tlaDir = Join-Path $env:TEMP "dblentry-tla"
        $traceDir = Join-Path $tlaDir "traces"
        New-Item -ItemType Directory -Force -Path $traceDir | Out-Null
        $jar = Join-Path $tlaDir "tla2tools.jar"
        if (-not (Test-Path $jar)) {
            curl.exe -fsSL -o $jar "https://github.com/tlaplus/tlaplus/releases/download/v1.8.0/tla2tools.jar"
            if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        }
        $env:DBLENTRY_TRACE_DIR = $traceDir
        cargo test --test protocol_verification test_emit_tla_traces_ -- --nocapture
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

        $specDir = Join-Path $Root "specs\tla"
        $hasJava = $null -ne (Get-Command java -ErrorAction SilentlyContinue)
        foreach ($backend in @("memory", "sqlite")) {
            $bDir = Join-Path $traceDir $backend
            Copy-Item (Join-Path $specDir "*.tla") $bDir -Force
            Copy-Item (Join-Path $specDir "*.cfg") $bDir -Force
            foreach ($spec in @("TransactionIsolationTrace", "CrashSafeIdempotencyTrace")) {
                Write-Host "=== Validating $backend trace against $spec.tla ===" -ForegroundColor Cyan
                if ($hasJava) {
                    $metaDir = Join-Path $tlaDir "meta-$backend-$spec"
                    java -XX:+UseParallelGC -cp $jar tlc2.TLC -workers auto -deadlock -metadir $metaDir -config (Join-Path $bDir "$spec.cfg") (Join-Path $bDir "$spec.tla")
                } else {
                    docker run --rm -v "${tlaDir}:/tla:ro" -v "${bDir}:/work:ro" eclipse-temurin:21-jre-alpine java -XX:+UseParallelGC -cp /tla/tla2tools.jar tlc2.TLC -workers auto -deadlock -metadir "/tmp/meta-$backend-$spec" -config "/work/$spec.cfg" "/work/$spec.tla"
                }
                if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
            }
        }
    }
}
function Target-Run           { Invoke-Step "run"         { cargo run -- --port $Port } }
function Target-RunRelease    { Invoke-Step "run-release" { cargo run --release -- --port $Port } }
function Target-RunUi {
    Invoke-Step "run-ui" {
        Push-Location "$Root\ui"
        try { npm run dev }
        finally { Pop-Location }
    }
}

function Target-Demo {
    Target-Build
    Target-BuildUi

    Write-Host ""
    Write-Host "============================================" -ForegroundColor Green
    Write-Host "  Starting DblEntry demo"                    -ForegroundColor Green
    Write-Host "  Backend: http://localhost:$Port"             -ForegroundColor Green
    Write-Host "  UI:      http://localhost:5173"              -ForegroundColor Green
    Write-Host "  Press Ctrl+C to stop"                       -ForegroundColor Green
    Write-Host "============================================" -ForegroundColor Green
    Write-Host ""

    $backend = $null
    $frontend = $null
    try {
        $backend = Start-Process -FilePath "cmd.exe" `
            -ArgumentList "/c","cargo","run","--","--port",$Port `
            -WorkingDirectory $Root `
            -PassThru -NoNewWindow
        Start-Sleep -Seconds 3

        $frontend = Start-Process -FilePath "cmd.exe" `
            -ArgumentList "/c","npm","run","dev" `
            -WorkingDirectory "$Root\ui" `
            -PassThru -NoNewWindow

        Write-Host "Both servers running. Press Ctrl+C to stop..." -ForegroundColor Yellow

        # Wait until either process exits or user presses Ctrl+C
        while ($true) {
            if ($backend.HasExited) {
                Write-Host "Backend exited (code $($backend.ExitCode))" -ForegroundColor Red
                break
            }
            if ($frontend.HasExited) {
                Write-Host "Frontend exited (code $($frontend.ExitCode))" -ForegroundColor Red
                break
            }
            Start-Sleep -Seconds 1
        }
    }
    finally {
        if ($backend -and -not $backend.HasExited) {
            Write-Host "Stopping backend..." -ForegroundColor Gray
            Stop-Process -Id $backend.Id -Force -ErrorAction SilentlyContinue
        }
        if ($frontend -and -not $frontend.HasExited) {
            Write-Host "Stopping frontend..." -ForegroundColor Gray
            Stop-Process -Id $frontend.Id -Force -ErrorAction SilentlyContinue
        }
        # Kill child processes (dblentry.exe spawned by cargo run)
        $dblProcs = Get-Process -Name "dblentry" -ErrorAction SilentlyContinue
        foreach ($p in $dblProcs) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue }
    }
}

function Target-Docker    { Invoke-Step "docker"     { docker build -t dblentry:latest . } }
function Target-DockerRun { Target-Docker; Invoke-Step "docker-run" { docker run --rm -p "${Port}:3000" dblentry:latest } }
function Target-Bench     { Invoke-Step "bench"      { cargo bench } }
function Target-Clean {
    Invoke-Step "clean" {
        cargo clean
        if (Test-Path "$Root\ui\node_modules") { Remove-Item -Recurse -Force "$Root\ui\node_modules" }
        if (Test-Path "$Root\ui\dist")         { Remove-Item -Recurse -Force "$Root\ui\dist" }
    }
}

# ---------------------------------------------------------------------------
# Dispatch
# ---------------------------------------------------------------------------

Set-Location $Root

switch ($Target) {
    "help"          { Target-Help }
    "build"         { Target-Build }
    "build-release" { Target-BuildRelease }
    "build-ui"      { Target-BuildUi }
    "build-all"     { Target-BuildAll }
    "test"          { Target-Test }
    "test-all"      { Target-TestAll }
    "tla"           { Target-Tla }
    "tla-trace"     { Target-TlaTrace }
    "lint"          { Target-Lint }
    "fmt"           { Target-Fmt }
    "fmt-check"     { Target-FmtCheck }
    "check"         { Target-Check }
    "run"           { Target-Run }
    "run-release"   { Target-RunRelease }
    "run-ui"        { Target-RunUi }
    "demo"          { Target-Demo }
    "docker"        { Target-Docker }
    "docker-run"    { Target-DockerRun }
    "bench"         { Target-Bench }
    "clean"         { Target-Clean }
    default {
        Write-Host "Unknown target: $Target" -ForegroundColor Red
        Target-Help
        exit 1
    }
}
