# Volna web app

The [GitHub Pages workflow](../.github/workflows/pages.yml) publishes the
standalone viewer at [ripopov.github.io/volna/](https://ripopov.github.io/volna/).
Pull requests run the browser checks. Successful builds on `main` deploy through
the repository's GitHub Actions Pages source.

## Build and preview

Initialize the VTR submodule with `git submodule update --init vtr` from the
repository root. The build requires Node.js 22.19+, the project's Rust toolchain
with the `wasm32-unknown-unknown` target and `rust-src`, wasm-bindgen-cli 0.2.128,
and a C compiler with WebAssembly support. On macOS, the build helper uses
Homebrew LLVM when Apple Clang lacks that target. The environment variables
`CC_wasm32_unknown_unknown` and `AR_wasm32_unknown_unknown` override tool selection.

From this directory, build and run the browser tests:

```sh
npm ci
npx playwright install chromium
npm run build
APP_BASE=/volna/ npm test
```

Serve `dist/` over HTTPS or from localhost. The deployment uses relative URLs,
so the same output serves from the root of a host or under a path prefix.
For example, run `python3 -m http.server --directory dist` and open
`http://localhost:8000/`. On hosts without cross-origin isolation headers,
the service worker supplies them for the viewer's background workers.
