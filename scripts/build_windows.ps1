<#
.SYNOPSIS
    Compile the Rust OCR core for Windows and bundle flutter_rust_ocr.dll.
.DESCRIPTION
    Runs cargo build --release in rust/ and copies flutter_rust_ocr.dll
    to windows/ and example build directories.
#>

param(
    [string]$Profile = "release"
)

$ErrorActionPreference = "Stop"

Write-Host "=====================================================" -ForegroundColor Cyan
Write-Host " Compilation de flutter_rust_ocr pour Windows (.dll)  " -ForegroundColor Cyan
Write-Host "=====================================================" -ForegroundColor Cyan

# Check Cargo
if (-not (Get-Command "cargo" -ErrorAction SilentlyContinue)) {
    Write-Error "Cargo n'a pas été trouvé dans le PATH. Veuillez installer Rust."
    exit 1
}

$RootDir = (Resolve-Path "$PSScriptRoot\..").Path
$RustDir = Join-Path $RootDir "rust"
$TargetDir = if ($Profile -eq "release") { Join-Path $RustDir "target\release" } else { Join-Path $RustDir "target\debug" }
$DllName = "flutter_rust_ocr.dll"

Push-Location $RustDir
try {
    Write-Host "-> Exécution de cargo build --$Profile..." -ForegroundColor Green
    if ($Profile -eq "release") {
        cargo build --release
    } else {
        cargo build
    }

    $DllPath = Join-Path $TargetDir $DllName
    if (Test-Path $DllPath) {
        Write-Host "`n[OK] DLL générée avec succès : $DllPath" -ForegroundColor Green

        # Copy to windows/ directory for CMake bundling
        $WindowsDir = Join-Path $RootDir "windows"
        Copy-Item -Path $DllPath -Destination "$WindowsDir\$DllName" -Force
        Write-Host "[OK] Copiée dans $WindowsDir\$DllName" -ForegroundColor White

        # Also copy to example build output folders if they exist
        $ExampleRunners = @(
            Join-Path $RootDir "example\build\windows\x64\runner\Debug",
            Join-Path $RootDir "example\build\windows\x64\runner\Release",
            Join-Path $RootDir "example\build\windows\runner\Debug",
            Join-Path $RootDir "example\build\windows\runner\Release"
        )
        foreach ($dir in $ExampleRunners) {
            if (Test-Path $dir) {
                Copy-Item -Path $DllPath -Destination (Join-Path $dir $DllName) -Force
                Write-Host "[OK] Copiée dans $dir\$DllName" -ForegroundColor White
            }
        }

        Write-Host "`nVous pouvez maintenant lancer l'application sur Windows :" -ForegroundColor Green
        Write-Host "cd example ; flutter run -d windows`n" -ForegroundColor Yellow
    } else {
        Write-Error "Le fichier $DllPath n'a pas été trouvé après la compilation."
    }
} finally {
    Pop-Location
}
