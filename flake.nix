{
  description = "yadbc: a native SQL client (PostgreSQL, SQLite) in Rust with GPUI";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    # GPUI uses unstable Rust features, so it (and therefore yadbc) needs nightly.
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    { self, nixpkgs, rust-overlay }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = nixpkgs.lib.genAttrs systems;

      pkgsFor =
        system:
        import nixpkgs {
          inherit system;
          overlays = [ rust-overlay.overlays.default ];
        };

      # The toolchain the package and the dev shell share.
      toolchainFor =
        pkgs:
        pkgs.rust-bin.nightly.latest.default.override {
          extensions = [
            "rust-src"
            "rust-analyzer"
            "clippy"
            "rustfmt"
          ];
        };
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = pkgsFor system;
          toolchain = toolchainFor pkgs;
          rustPlatform = pkgs.makeRustPlatform {
            cargo = toolchain;
            rustc = toolchain;
          };
          yadbc = rustPlatform.buildRustPackage {
            pname = "yadbc";
            version = (builtins.fromTOML (builtins.readFile ./crates/app/Cargo.toml)).package.version;

            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;

            # The DB tests need live servers (see README); don't run them here.
            doCheck = false;

            nativeBuildInputs = with pkgs; [
              pkg-config
            ];

            buildInputs = with pkgs; [
              # nixpkgs' cargo setup forces aws-lc-sys and rusqlite to link
              # system libraries instead of their vendored C sources.
              aws-lc
              sqlite
              # GPUI / wgpu on Linux: Wayland + X11, Vulkan, fonts.
              libxkbcommon
              wayland
              libx11
              libxcb
              vulkan-loader
              libglvnd
              fontconfig
              freetype
            ];

            meta = {
              description = "A native SQL client (PostgreSQL, SQLite) in Rust with GPUI";
              homepage = "https://github.com/lamg/yadbc";
              mainProgram = "yadbc";
              platforms = pkgs.lib.platforms.linux;
            };
          };
        in
        {
          inherit yadbc;
          yadbc-mcp = yadbc;
          default = yadbc;
        }
      );

      # `nix run github:lamg/yadbc` (or `#yadbc`, `#yadbc-mcp`) runs these.
      apps = forAllSystems (
        system:
        let
          inherit (self.packages.${system}) yadbc;
        in
        {
          yadbc = {
            type = "app";
            program = "${yadbc}/bin/yadbc";
          };
          yadbc-mcp = {
            type = "app";
            program = "${yadbc}/bin/yadbc-mcp";
          };
          default = self.apps.${system}.yadbc;
        }
      );

      formatter = forAllSystems (system: (pkgsFor system).nixfmt);

      devShells = forAllSystems (
        system:
        let
          pkgs = pkgsFor system;
        in
        {
          default = pkgs.mkShell {
            inputsFrom = [ self.packages.${system}.yadbc ];
            packages = [ (toolchainFor pkgs) ];
          };
        }
      );
    };
}
