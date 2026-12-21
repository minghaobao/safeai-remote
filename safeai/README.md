# Building safeai-remote (macOS)

A headless viewer added to RustDesk 1.5.5; see `docs/VIEWER.md`. Licence: AGPL-3.0.

Needs Rust, the Xcode command line tools, CMake, nasm and pkg-config. The codec libraries
come from vcpkg at the revision in `vcpkg.json`, built for macOS 11 and later:

```sh
cd safeai
vcpkg install --triplet arm64-osx --host-triplet arm64-osx --x-install-root="$DEPS"
cd ..
export VCPKG_ROOT="$DEPS" VCPKG_INSTALLED_ROOT="$DEPS" MACOSX_DEPLOYMENT_TARGET=11.0
cargo build --release --locked --bin safeai-remote
```

`$DEPS` is any folder outside this repository. For Intel use the triplet `x64-osx` (the
host triplet stays that of the build machine) and `--target x86_64-apple-darwin`.
