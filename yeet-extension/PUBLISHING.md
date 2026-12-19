# Releasing Yeet

The daemon, the Studio plugin and the extension share one version and ship
from the same commit. A plugin and a daemon from different commits can lose
edits, so never publish one part alone.

## 1. Bump the version

Change it in every place, then run the tests:

- `yeet-daemon/Cargo.toml` (and `cargo update -p yeet-daemon` for the lock file)
- `yeet-extension/package.json`, `package-lock.json` and `EXPECTED_DAEMON_VERSION`
  in `yeet-extension/src/extension.ts`
- `PLUGIN_VERSION` in `yeet-plugin/src/ui/Widget.luau` and `src/net/Discovery.luau`,
  the banner in `yeet-plugin/src/init.server.luau`, and `yeet-plugin/wally.toml`

If the wire protocol changed in a way an older part can't handle, also raise
`MIN_COMPATIBLE_PLUGIN_VERSION` (daemon `main.rs`) and
`MIN_COMPATIBLE_DAEMON_VERSION` (plugin `sync/Applier.luau`) together.

Tests: `cargo test --workspace -- --test-threads=1` in `yeet-daemon`,
`lune run tests/<file>.luau` for each file in `yeet-plugin/tests`, and
`npm run typecheck` in `yeet-extension`.

## 2. Write the changelog

Add a `## [X.Y.Z]` section at the top of the root `CHANGELOG.md`. The release
workflow uses that section as the release notes and ships the file inside the
extension.

## 3. Tag

Merge into `main`, then push a `vX.Y.Z` tag. `.github/workflows/release.yml`
checks that the tag matches every version, builds the daemon, packages the
extension with the daemon inside, builds `Yeet.rbxm` with Rojo, and creates the
GitHub release with `yeet-daemon-windows-x64.exe`, `yeet-X.Y.Z.vsix` and
`Yeet.rbxm`.

## 4. Publish the extension

Download the `.vsix` from the release, then:

```
npx @vscode/vsce publish --packagePath yeet-X.Y.Z.vsix
npx ovsx publish yeet-X.Y.Z.vsix -p <Open VSX token>
```

`vsce` asks for a Marketplace token for the `conceptionworld` publisher.

## 5. Publish the plugin

Insert `Yeet.rbxm` from the release into a place in Studio, right-click the plugin script and
use **Publish as Plugin**, choosing the existing Yeet asset to overwrite it.

## 6. Update Fluw

Fluw bundles the daemon. Set `VERSION` in `src-tauri/src/yeet/daemon.rs` to the
new version and the Yeet tag in `.github/workflows/release.yml`.
