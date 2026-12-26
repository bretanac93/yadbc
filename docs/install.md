# Installing yadbc

**Linux and macOS**, the latest release for your user (no root):

```sh
curl -fsSL https://raw.githubusercontent.com/bretanac93/yadbc/master/install.sh | sh
```

**Windows**: `yadbc-windows-x86_64-setup.exe` from [releases](https://github.com/bretanac93/yadbc/releases/latest), a setup wizard that installs for your user (no admin), with a Start menu entry and an uninstaller.

On Linux the script puts `yadbc` and `yadbc-mcp` in `~/.local/bin`, with a desktop entry; on macOS, `yadbc.app` in `~/Applications`. On **NixOS** it installs the [flake](#with-nix) with `nix profile` instead, since prebuilt Linux binaries can't start there.

**Other ways:**

| | |
|---|---|
| Linux, any distro | `yadbc-<arch>.AppImage` from [releases](https://github.com/bretanac93/yadbc/releases): `chmod +x` and run (on NixOS: `appimage-run`, or Nix below) |
| macOS (Homebrew) | `brew install --cask bretanac93/tap/yadbc` |
| Windows (Scoop) | `scoop bucket add bretanac93 https://github.com/bretanac93/scoop-bucket` then `scoop install yadbc` |
| Nix, NixOS included | `nix profile install github:bretanac93/yadbc` ([more](#with-nix)) |
| Anything else | the archives on [releases](https://github.com/bretanac93/yadbc/releases), checked by `SHA256SUMS` |

The macOS app isn't notarized yet: the install script and the cask clear its quarantine flag so it opens. From a downloaded zip, run `xattr -dr com.apple.quarantine yadbc.app` once. The Windows installer isn't signed yet either: SmartScreen warns "Windows protected your PC"; choose **More info → Run anyway**.

**Updates**: yadbc asks GitHub for the latest release at start and once a day, and offers it in a bar at the top. Copies installed with the install script or the Windows installer update themselves (**Update and restart**); Homebrew, Scoop and Nix copies show the command that updates them. Turn the check off in Settings → General → Updates.

**From source**, with stable Rust. On Linux you also need the Wayland/X11, fontconfig and Vulkan development packages (the list is in [`.github/workflows/rust.yml`](../.github/workflows/rust.yml)).

```sh
git clone https://github.com/bretanac93/yadbc && cd yadbc
cargo run --release --bin yadbc
```

## With Nix

Linux x86_64/aarch64, NixOS included; the first run builds from source.

```sh
nix run github:bretanac93/yadbc               # the app
nix profile install github:bretanac93/yadbc   # installed, with yadbc-mcp
nix run github:bretanac93/yadbc#yadbc-mcp     # the MCP server
nix build github:bretanac93/yadbc             # binaries in ./result/bin
```

`nix develop` gives a shell with the toolchain and the native libraries the build links against.
