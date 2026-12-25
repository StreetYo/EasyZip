# Собрать выпуск: установщик и обе программы — в dist.
#   pwsh tools\release.ps1
# Пути этого компьютера (папка пользователя, папка проекта) в программы не попадают.
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
$cargo = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$env:CARGO_ENCODED_RUSTFLAGS = @(
    "--remap-path-prefix=$env:USERPROFILE=~"
    "--remap-path-prefix=$root=easyzip"
    "--remap-path-prefix=$cargo=cargo"
) -join [char]0x1f

Push-Location $root
try {
    cargo build --release --bins --example make_setup
    if ($LASTEXITCODE) { throw 'сборка не удалась' }
    foreach ($exe in 'easyzip', 'easyzip-cli', 'easyzip-setup') {
        $text = [Text.Encoding]::Latin1.GetString([IO.File]::ReadAllBytes("$root\target\release\$exe.exe"))
        if ($text.Contains($env:USERPROFILE)) { throw "$exe.exe содержит путь $env:USERPROFILE" }
    }
    & "$root\target\release\examples\make_setup.exe"
    if ($LASTEXITCODE) { throw 'установщик не собран' }
    Copy-Item "$root\target\release\easyzip.exe", "$root\target\release\easyzip-cli.exe" "$root\dist"
}
finally { Pop-Location }
