# QuotaRibbon

QuotaRibbon shows Claude Code, Codex and Antigravity usage on the right side of the Herdr tab bar, using the official CLIs without sending prompts or reading credential files.

![Herdr tab bar showing Claude at 42% of its five-hour limit, resetting in 3h 10m, and Codex at 18% of its seven-day limit, resetting in 1d+](docs/images/tab-bar.png)

## Requirements

- macOS 11 or later and Herdr 0.9.5 or later.
- Sign in to at least one supported CLI with a subscription or eligible Antigravity account. Antigravity requires `agy` 1.5.27 or later.
- Run `herdr integration install <service>` for each service you use (`claude`, `codex` or `antigravity-cli`). The tab bar only shows services with an integration and a signed-in CLI.

## Install and update

1. Run `herdr plugin install --yes fluzzy/herdr-quotaribbon`. The build hook downloads the universal macOS binary for Apple silicon and Intel from the GitHub release matching the manifest version and verifies it against `SHA256SUMS`.
2. Run **QuotaRibbon: Set up tab bar** with `herdr plugin action invoke fluzzy.herdr-quotaribbon.setup` and approve the preview. It installs the launcher, adds the tab-bar entry, keeps up to five config backups in the plugin state directory, and offers to reload Herdr's config.

Update with `herdr plugin update --yes fluzzy/herdr-quotaribbon`. The tab bar picks up 0.2.x updates within a few seconds while Herdr is running. Updates reuse the ref chosen with `--ref`. Reinstall without `--ref` to follow the default branch.

## Usage

| Action | ID |
| --- | --- |
| QuotaRibbon: Settings | `settings` |
| QuotaRibbon: Refresh limits | `refresh` |
| QuotaRibbon: Set up tab bar | `setup` |
| QuotaRibbon: Remove from tab bar | `detach` |
| QuotaRibbon: Toggle Claude | `toggle-claude` |
| QuotaRibbon: Toggle Codex | `toggle-codex` |
| QuotaRibbon: Toggle Antigravity | `toggle-agy` |

**QuotaRibbon: Settings** previews the tab bar and saves changes as you make them. Use `1`, `2` and `3` to toggle Claude, Codex and Antigravity, respectively. Antigravity is off by default.
Use `m` for used or remaining, `f` for full or compact, `r` for reset times, `l` for window labels, `i` to cycle through 1, 2, 5 or 10 minutes (default 2), and `q` to close.

![QuotaRibbon Settings showing a tab-bar preview, Claude and Codex on, Antigravity off, and display and refresh controls](docs/images/settings.png)

Add this to your Herdr key bindings to refresh with `prefix+u`.

```toml
[[keys.command]]
key = "prefix+u"
type = "plugin_action"
command = "fluzzy.herdr-quotaribbon.refresh"
```

## Display

A dot (`·`) separates services. Reset times of a day or more show whole days such as `1d+`. The line compacts if it exceeds 80 characters.

## Upgrading from 0.1

- For a GitHub install, run the update command above. For a linked checkout, run `herdr plugin unlink fluzzy.herdr-quotaribbon`, then the install command above.
- Run **QuotaRibbon: Set up tab bar** and approve the installation to activate the new launcher. Restarting the Herdr server also activates it and ends running pane processes.
- Existing settings still load. In key bindings, replace `claude-on` and `claude-off` with `toggle-claude`, `codex-on` and `codex-off` with `toggle-codex`, and `interval` and `diagnostics` with `settings`.

## Uninstall

Run **QuotaRibbon: Remove from tab bar** and approve the removal, then run `herdr plugin uninstall fluzzy.herdr-quotaribbon` or `herdr plugin unlink fluzzy.herdr-quotaribbon` for a linked checkout.

## Development

From the checkout, run `cargo build --locked`, `mkdir -p bin`, `install -m 755 target/debug/quotaribbon bin/quotaribbon` and `herdr plugin link .`.
Linking skips the build hook. In a release checkout, run `/bin/sh scripts/install.sh` in place of the build and copy steps to use the published binary.

## Releases

1. Set the same version in `Cargo.toml` and `herdr-plugin.toml`, update `Cargo.lock`, and push a `v<version>` tag on the release commit.
2. Wait for the **Release** workflow to publish the signed universal binary and `SHA256SUMS`.
3. Move the default branch to the release commit so unpinned installs and updates find the new version once its release assets are available.

MIT. See [LICENSE](LICENSE).
