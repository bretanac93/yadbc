{
  description = "yadbc: a native SQL client (PostgreSQL, MySQL, SQLite) in Rust with GPUI";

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

            # The DB tests need live servers (see CONTRIBUTING.md); don't run them here.
            doCheck = false;

            nativeBuildInputs = with pkgs; [
              pkg-config
              patchelf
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

            # GPUI loads Wayland (and wgpu loads Vulkan/EGL) with dlopen at
            # runtime, so they are not DT_NEEDED and nixpkgs' shrink-rpath
            # drops them from RUNPATH -- the app then panics with "failed to
            # connect to Wayland compositor: The wayland library could not
            # be loaded" unless LD_LIBRARY_PATH happens to cover it.
            # Put the dlopened libraries back on the rpath explicitly.
            postFixup = ''
              patchelf --add-rpath ${pkgs.lib.makeLibraryPath (
                with pkgs;
                [
                  wayland
                  vulkan-loader
                  libglvnd
                  libxkbcommon
                  libx11
                  libxcb
                  fontconfig
                  freetype
                ]
              )} $out/bin/yadbc
            '';

            meta = {
              description = "A native SQL client (PostgreSQL, MySQL, SQLite) in Rust with GPUI";
              homepage = "https://github.com/bretanac93/yadbc";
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

      # `nix run github:bretanac93/yadbc` (or `#yadbc`, `#yadbc-mcp`) runs these.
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

      devShells =
        forAllSystems (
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
        )
        # macOS has no package (it's built by release.yml), only a shell to
        # build and run from source: Nix's clang brings the SDK and libiconv,
        # which a clang outside Xcode can't find.
        // nixpkgs.lib.genAttrs [ "aarch64-darwin" "x86_64-darwin" ] (
          system:
          let
            pkgs = pkgsFor system;
          in
          {
            default = pkgs.mkShell {
              packages = [
                (toolchainFor pkgs)
                pkgs.pkg-config
                pkgs.libiconv
              ];
            };
          }
        );
    };
}
