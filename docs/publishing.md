# Publishing to npm

Two packages are published, at the same version:

- `@strangecyan/vignette`, from `packages/vignette`: compiled ESM and declarations from `dist`, plus
  the vendored Yoga wasm.
- `@strangecyan/vignette-moq`, from `packages/moq`: compiled ESM and declarations from `dist`. Its
  peer range asks for the `@strangecyan/vignette` of the same release.

Each package includes its OBS executable in `bin/<platform>-<arch>/` for macOS and Linux (arm64 and
x64) and Windows (x64). The release workflow collects all five builds.
`publishConfig.executableFiles` tells pnpm to retain execute permissions in each tarball. The
standalone renderer, Chromium and FFmpeg ship separately as GitHub Release archives.

## Trusted publishing

Both packages on npm must trust this GitHub Actions publisher:

- Organization or user: `changesbyjames`
- Repository: `vignette`
- Workflow filename: `release.yml`
- Allowed action: `npm publish`

The release workflow uses a GitHub-hosted runner, npm CLI 11 or newer, and `id-token: write`. It has
no npm token; trusted publishing attaches provenance. Once OIDC publishing is verified, require
two-factor authentication for publishing and disallow tokens.

## Release

1. Set the same version in the root and both npm manifests, in the Rust workspace and in its local
   crate dependency ranges. Set moq's `@strangecyan/vignette` peer range to `^<version>`.
2. Refresh the lockfiles with `pnpm install` and `cargo metadata --format-version 1`.
3. Run `pnpm ready` to build, typecheck, test, lint, check formatting, inspect the npm package and
   run the browser suite.
4. Check the pull request's native archives and npm packing jobs. Publish a non-prerelease GitHub
   Release tagged `v<version>` at the merged commit.

The workflow reruns `pnpm ready` and checks the release tag against the npm and Rust versions.
`pnpm publish:npm --pack-only` packs both tarballs, extracts each one and checks the ten executables
against the platform builds. Only the release job has permission to publish. It downloads those
verified tarballs and publishes Vignette first so the MoQ package's peer dependency is available.
Pull requests and prereleases never publish to npm.
