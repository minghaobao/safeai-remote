# Building safeai-remote (macOS)

A headless viewer added to RustDesk 1.5.5; see `docs/VIEWER.md`. Licence: AGPL-3.0.

Needs Rust, the Xcode command line tools, CMake, nasm and pkg-config. The codec libraries
come from vcpkg at the revision in `vcpkg.json`, built for macOS 11 and later:

```sh
cd safeai
vcpkg install --triplet arm64-osx --host-triplet arm64-osx --x-install-root="$DEPS/installed"
cd ..
export VCPKG_ROOT="$DEPS" VCPKG_INSTALLED_ROOT="$DEPS/installed" MACOSX_DEPLOYMENT_TARGET=11.0
cargo build --release --locked --bin safeai-remote
```

`$DEPS` is any folder outside this repository, one per architecture: vcpkg removes
the other triplet's packages from a folder it installs into. Some crates read
`VCPKG_ROOT/installed`, others `VCPKG_INSTALLED_ROOT`, hence both. For Intel use the triplet `x64-osx` (the
host triplet stays that of the build machine) and `--target x86_64-apple-darwin`.

# Building safeai-remote (Windows)

Needs the Visual Studio 2022 C++ build tools, Rust (`x86_64-pc-windows-msvc`), Git and
LLVM (for bindgen; set `LIBCLANG_PATH` to its `bin`). The codec libraries come from vcpkg
as a static triplet (the crate links the C runtime statically, see `.cargo/config.toml`):

```powershell
git clone https://github.com/microsoft/vcpkg $DEPS; & $DEPS\bootstrap-vcpkg.bat -disableMetrics
cd safeai
& $DEPS\vcpkg.exe install --triplet x64-windows-static --host-triplet x64-windows-static "--x-install-root=$DEPS\installed"
cd ..
$env:VCPKG_ROOT = $DEPS; $env:VCPKG_INSTALLED_ROOT = "$DEPS\installed"
cargo build --release --locked --bin safeai-remote
```

On Windows the pictures go through a named file mapping (`Local\safeai-remote.…`) and
keys arrive as Windows virtual keys with their scan codes; see `docs/VIEWER.md`.
