# CMake(Visual Studio에 들어 있는 것)를 PATH에 넣고 libclang 위치를 잡은 뒤 cargo를 실행한다.
#   llama.cpp를 소스로 빌드하는 데 CMake가, Rust 바인딩(bindgen)을 만드는 데 libclang이 필요하다.
#   예) .\scripts\build.ps1                 → cargo build --release
#       .\scripts\build.ps1 clippy --release
$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
$Root = Resolve-Path (Join-Path $PSScriptRoot "..")

if (-not (Get-Command cmake -ErrorAction SilentlyContinue)) {
    $Vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
    $Vs = & $Vswhere -latest -products * -property installationPath
    $CmakeBin = Join-Path $Vs "Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin"
    if (-not (Test-Path "$CmakeBin\cmake.exe")) { throw "CMake를 찾을 수 없습니다. Visual Studio Build Tools의 'C++ CMake tools'를 설치하세요." }
    $env:PATH = "$env:PATH;$CmakeBin"
}

# libclang: LLVM이 없으면 pip의 libclang 휠(libclang.dll 포함)을 target\tools 에 받아 쓴다.
if (-not $env:LIBCLANG_PATH) {
    $ClangDir = Join-Path $Root "target\tools\libclang"
    $Native = Join-Path $ClangDir "clang\native"
    if (-not (Test-Path "$Native\libclang.dll")) {
        & python -m pip install --quiet --target $ClangDir libclang
        if ($LASTEXITCODE -ne 0) { throw "libclang을 받지 못했습니다. LLVM을 설치하고 LIBCLANG_PATH를 지정하세요." }
    }
    $env:LIBCLANG_PATH = $Native
}

if ($args.Count -eq 0) { $args = @("build", "--release") }

# GPU 번역(--features gpu, Vulkan): Visual Studio 생성기는 llama.cpp의 셰이더 생성 하위 프로젝트에서
#   실패하므로(TrackFileAccess=false와 충돌) Ninja와 VS 개발자 환경을 쓴다. Vulkan SDK가 필요하다.
if ($args -match "gpu") {
    if (-not $env:VULKAN_SDK) {
        $env:VULKAN_SDK = [Environment]::GetEnvironmentVariable("VULKAN_SDK", "Machine")
        if (-not $env:VULKAN_SDK) { throw "Vulkan SDK가 없습니다. winget install KhronosGroup.VulkanSDK" }
    }
    $Vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
    $Vs = & $Vswhere -latest -products * -property installationPath
    $Vcvars = Join-Path $Vs "VC\Auxiliary\Build\vcvars64.bat"
    & cmd /c "`"$Vcvars`" >nul && set" | ForEach-Object {
        if ($_ -match "^([^=]+)=(.*)$") { Set-Item -Path "env:$($Matches[1])" -Value $Matches[2] }
    }
    $env:PATH = "$env:VULKAN_SDK\Bin;$Vs\Common7\IDE\CommonExtensions\Microsoft\CMake\Ninja;$env:PATH"
    $env:CMAKE_GENERATOR = "Ninja"
    # CPU 빌드와 섞이지 않게 따로 둔다.
    if (-not $env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR = Join-Path $Root "target\vulkan" }
}
Push-Location $Root
try { & cargo @args; exit $LASTEXITCODE } finally { Pop-Location }
