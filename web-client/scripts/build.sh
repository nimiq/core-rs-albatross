#!/bin/bash

set -e

# TODO: Disable rust compiler warnings with [lints] table in Cargo.toml when it becomes stable in 1.75 (https://github.com/rust-lang/cargo/issues/12115)

# Defaults
CARGO_PROFILE="release-wasm"
CARGO_TARGET="wasm32-unknown-unknown"
TARGETS="bundler,web,nodejs,types"
RUN_WASM_OPT=true
BUILD_LAUNCHER=true
BUILD_LIB=true

# Parse command line arguments - all arguments are optional
while [[ "$#" -gt 0 ]]; do
    case $1 in
        --cargo-profile) CARGO_PROFILE="$2"; shift ;;
        --cargo-target) CARGO_TARGET="$2"; shift ;;
        --cargo-dir) CARGO_OUTPUT="$2/nimiq_web_client.wasm"; shift ;;
        -o|--only) TARGETS="$2"; shift ;;
        --skip-wasm-opt) RUN_WASM_OPT=false ;;
        --skip-launcher) BUILD_LAUNCHER=false ;;
        --skip-lib) BUILD_LIB=false ;;
        *) echo "Unknown argument: $1"; exit 1 ;;
    esac
    shift
done

CARGO_OUTPUT=${CARGO_OUTPUT:-"../target/$CARGO_TARGET/$CARGO_PROFILE/nimiq_web_client.wasm"}

# Compile web-client to WASM for a given feature set
# $1: features to enable
function compile() {
    FEATURES=$1

    echo "Compiling WASM for $FEATURES..."

    # Compile web-client to WASM
    cargo build --profile "$CARGO_PROFILE" --target "$CARGO_TARGET" --no-default-features --features "$FEATURES"
}

# Generate WASM for a given type and target
# $1: Type (main, worker)
# $2: Target (bundler, web, nodejs, no-modules, deno)
# $3: Output directory (optional, default: ./dist/$2/$1-wasm)
function generate() {
    TYPE=$1
    TARGET=$2
    OUT_DIR=${3:-"./dist/$TARGET/$TYPE-wasm"}

    BINDGEN_OUTPUT="$OUT_DIR/index_bg.wasm"
    OPT_OUTPUT="$BINDGEN_OUTPUT.opt"

    echo "Generating $TYPE WASM for target $TARGET..."

    # Generate JS bindings (also generates a GC'd WASM file)
    wasm-bindgen --weak-refs --target "$TARGET" --out-name index --out-dir "$OUT_DIR" --no-typescript "$CARGO_OUTPUT"

    if [ "$RUN_WASM_OPT" = "true" ]; then
        echo "Optimizing $TYPE WASM..."
        # Optimize bindgen's WASM output for size
        wasm-opt "$BINDGEN_OUTPUT" -Os -o "$OPT_OUTPUT"
        # Replace bindgen's WASM output with the optimized one
        mv "$OPT_OUTPUT" "$BINDGEN_OUTPUT"
    fi
}

# Prepare build environment
LOCKED_WASM_BINDGEN_VERSION=$(awk '
    $0 == "name = \"wasm-bindgen\"" { found = 1; next }
    found && /^version = / { gsub(/version = "|"/, ""); print; exit }
' ../Cargo.lock)

if [ -z "$LOCKED_WASM_BINDGEN_VERSION" ]; then
    echo "Error: could not resolve wasm-bindgen version from ../Cargo.lock" >&2
    exit 1
fi

# A repo-local install of the locked wasm-bindgen-cli. It lives in the cargo target
# dir so it is gitignored, never touches a global install, and is cached by the
# upgrade-dashboard compose setup's target-dir volume.
WASM_BINDGEN_ROOT="${CARGO_TARGET_DIR:-../target}/wasm-bindgen"
mkdir -p "$WASM_BINDGEN_ROOT"
WASM_BINDGEN_ROOT=$(cd "$WASM_BINDGEN_ROOT" && pwd)
export PATH="$WASM_BINDGEN_ROOT/bin:$PATH"

# Install the locked version unless a matching wasm-bindgen (local or global, e.g.
# preinstalled by CI) is already on the PATH.
INSTALLED_WASM_BINDGEN_VERSION=$(wasm-bindgen --version 2>/dev/null | awk '{print $2}')
if [ "$INSTALLED_WASM_BINDGEN_VERSION" != "$LOCKED_WASM_BINDGEN_VERSION" ]; then
    echo "Installing wasm-bindgen-cli $LOCKED_WASM_BINDGEN_VERSION (found: ${INSTALLED_WASM_BINDGEN_VERSION:-none})..."
    cargo install --locked --root "$WASM_BINDGEN_ROOT" "wasm-bindgen-cli@$LOCKED_WASM_BINDGEN_VERSION"
fi
if ! command -v wasm-opt &> /dev/null
then
    BINARYEN_VERSION=129
    BINARYEN_FOLDER="binaryen-version_$BINARYEN_VERSION"

    # Determine the binaryen release asset for the current platform
    case "$(uname -s)" in
        Linux)  BINARYEN_OS="linux" ;;
        Darwin) BINARYEN_OS="macos" ;;
        *) echo "Error: no automatic wasm-opt download for OS '$(uname -s)'." >&2
           echo "Install binaryen $BINARYEN_VERSION manually and put wasm-opt on your PATH." >&2
           exit 1 ;;
    esac

    case "$(uname -m)" in
        x86_64|amd64) BINARYEN_ARCH="x86_64" ;;
        # binaryen names its arm64 assets "arm64" for macOS but "aarch64" for linux
        arm64|aarch64) [ "$BINARYEN_OS" = "macos" ] && BINARYEN_ARCH="arm64" || BINARYEN_ARCH="aarch64" ;;
        *) echo "Error: no automatic wasm-opt download for architecture '$(uname -m)'." >&2
           echo "Install binaryen $BINARYEN_VERSION manually and put wasm-opt on your PATH." >&2
           exit 1 ;;
    esac

    BINARYEN_ASSET="$BINARYEN_FOLDER-$BINARYEN_ARCH-$BINARYEN_OS"

    # Test if wasm-opt is already downloaded
    if [ -f "$BINARYEN_FOLDER/bin/wasm-opt" ]; then
        export PATH="$PATH:$(pwd)/$BINARYEN_FOLDER/bin"
    else
        echo "Downloading wasm-opt $BINARYEN_VERSION ($BINARYEN_ARCH-$BINARYEN_OS)..."
        # Download release from GitHub
        curl "https://github.com/WebAssembly/binaryen/releases/download/version_$BINARYEN_VERSION/$BINARYEN_ASSET.tar.gz" --location --output binaryen.tar.gz
        # Extract archive
        tar -xzf binaryen.tar.gz
        # Delete archive
        rm binaryen.tar.gz
        # Keep bin/ and lib/ together: the macOS wasm-opt resolves libbinaryen.dylib via @loader_path/../lib
        rm -rf "./$BINARYEN_FOLDER/include"
        export PATH="$PATH:$(pwd)/$BINARYEN_FOLDER/bin"
    fi
fi

contains() { case $2 in *$1* ) return 0;; *) return 1;; esac ;}

# Primitives
compile "primitives"
if contains "bundler" "$TARGETS"; then
    generate "main" "bundler"
fi
if contains "web" "$TARGETS"; then
    generate "main" "web"
fi
if contains "nodejs" "$TARGETS"; then
    generate "main" "nodejs"
fi

# Client
compile "client"
if contains "bundler" "$TARGETS"; then
    generate "worker" "bundler"
fi
if contains "web" "$TARGETS"; then
    generate "worker" "no-modules" "./dist/web/worker-wasm"
fi
if contains "nodejs" "$TARGETS"; then
    generate "worker" "nodejs"
fi

# Crypto
compile "crypto"
if contains "bundler" "$TARGETS"; then
    generate "crypto" "bundler"
fi
if contains "web" "$TARGETS"; then
    generate "crypto" "no-modules" "./dist/web/crypto-wasm"
fi
if contains "nodejs" "$TARGETS"; then
    generate "crypto" "nodejs"
fi

# Types
if contains "types" "$TARGETS"; then
    echo "Building types..."
    compile "client,crypto,primitives"
    wasm-bindgen --weak-refs --target web --out-name web --out-dir dist/types/wasm "$CARGO_OUTPUT"
    wasm-bindgen --weak-refs --target bundler --out-name bundler --out-dir dist/types/wasm "$CARGO_OUTPUT"
    find dist/types/wasm ! -name 'web.d.ts' ! -name 'bundler.d.ts' -type f -exec rm {} +

    # The generated classes implement `[Symbol.dispose]()`, but `Symbol.dispose` is only declared in TypeScript's
    # `esnext.disposable` lib. Declare it in the declarations themselves, so they also typecheck for consumers whose
    # `lib` setting doesn't include it (e.g. `"lib": ["ES2021", "DOM"]`, without `skipLibCheck`).
    # We only declare `Symbol.dispose` instead of referencing the whole `esnext.disposable` lib, which would add types
    # like `DisposableStack` to the consumer's globals (that might not exist at runtime) and fails on TypeScript < 5.2.
    for DTS_FILE in dist/types/wasm/*.d.ts; do
        if grep -q 'Symbol\.dispose' "$DTS_FILE" && ! grep -q 'readonly dispose: unique symbol;' "$DTS_FILE"; then
            cat >> "$DTS_FILE" <<'DTS'

declare global {
    interface SymbolConstructor {
        readonly dispose: unique symbol;
    }
}
DTS
        fi
    done

    # Byte arrays returned from wasm (`Vec<u8>`, or a `js_sys::Uint8Array` created from a slice) are fresh copies in
    # their own ArrayBuffer, but wasm-bindgen types them as a bare `Uint8Array`, which TypeScript >= 5.7 reads as
    # `Uint8Array<ArrayBufferLike>` and WebCrypto doesn't accept as `BufferSource`. Require such return types to be
    # declared with `#[wasm_bindgen(unchecked_return_type = "ReturnType<Uint8Array['slice']>")]` (or with `[]` for
    # `Vec<Uint8Array>`), which is `Uint8Array<ArrayBuffer>` on TypeScript >= 5.7 and `Uint8Array` before.
    # A function that returns a `Uint8Array` it didn't create (e.g. one passed in from JS, which might be a view on a
    # `SharedArrayBuffer`) must not claim that. It can opt out with `ReturnType<Uint8Array['subarray']>`, which is
    # `Uint8Array<ArrayBufferLike>` on TypeScript >= 5.7 and `Uint8Array` before.
    # The check covers methods, getters and properties, optionally `| undefined` and/or wrapped in a `Promise`. It
    # would also flag input-only fields from custom TypeScript sections, if any are added.
    # TODO: Once we can update to wasm-bindgen >= 0.2.128 (see #4103), consider `--ts-typed-array-buffers`, which does
    #  this automatically for `Vec<u8>` returns. It emits `Uint8Array<ArrayBuffer>`, which TypeScript < 5.7 rejects, so
    #  it would have to be rewritten to the portable form here, and it skips `js_sys::Uint8Array` returns.
    BARE_UINT8ARRAY_RETURN='(\)|^ *(readonly )?[A-Za-z_$][A-Za-z0-9_$]*\??): (Uint8Array(\[\])?|Promise<Uint8Array(\[\])?( \| undefined)?>)( \| undefined)?;$'
    if grep -nE "$BARE_UINT8ARRAY_RETURN" dist/types/wasm/*.d.ts >&2; then
        echo "Error: The return types above are a bare Uint8Array, which TypeScript >= 5.7 doesn't accept as BufferSource." >&2
        echo "If the function returns a fresh copy (a Vec<u8>, or a Uint8Array created from a slice), declare it with" >&2
        echo "#[wasm_bindgen(unchecked_return_type = \"ReturnType<Uint8Array['slice']>\")]." >&2
        echo "If it returns a Uint8Array it didn't create (e.g. one passed in from JS), declare it with" >&2
        echo "#[wasm_bindgen(unchecked_return_type = \"ReturnType<Uint8Array['subarray']>\")] instead." >&2
        exit 1
    fi
fi

# Build launcher
if [ "$BUILD_LAUNCHER" = "true" ]; then
    echo "Building launcher..."
    ./scripts/build-launcher.sh
fi

# Build lib
if [ "$BUILD_LIB" = "true" ]; then
    echo "Building lib..."
    ./scripts/build-lib.sh
fi
