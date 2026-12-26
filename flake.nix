{
  description = "craft-builder: sync, build and release the craft forks";

  inputs = {
    my-nixpkgs.url = "github:evictedcucumber/nixpkgs";
    nixpkgs.follows = "my-nixpkgs/nixpkgs";
  };

  outputs = {
    self,
    nixpkgs,
    my-nixpkgs,
    ...
  }: let
    system = "x86_64-linux";
    pkgs = import nixpkgs {
      inherit system;
      overlays = [my-nixpkgs.overlays.default];
    };

    rust = pkgs.rustToolchainFor ./.;

    # Tools the builds run; `stdenv.cc` is the host C compiler for build scripts.
    runtimeTools = with pkgs; [
      rust
      cargo-zigbuild
      zig
      cargo-xwin
      llvmPackages.clang-unwrapped
      llvmPackages.lld
      llvmPackages.llvm
      sccache
      git
      pkg-config
      stdenv.cc
    ];

    # Puts alsa.pc on PKG_CONFIG_PATH for the cargo builds of the apps, in the wrapper and the dev shell.
    alsaPkgConfig = "${pkgs.alsa-lib.dev}/lib/pkgconfig";
  in {
    packages.${system}.default =
      (pkgs.makeRustPlatform {
        cargo = rust;
        rustc = rust;
      }).buildRustPackage {
        pname = "craft-builder";
        version = (pkgs.lib.importTOML ./Cargo.toml).package.version;
        src = pkgs.lib.fileset.toSource {
          root = ./.;
          fileset = pkgs.lib.fileset.unions [
            ./Cargo.toml
            ./Cargo.lock
            ./src
            ./tests
          ];
        };
        cargoLock.lockFile = ./Cargo.lock;

        nativeBuildInputs = with pkgs; [pkg-config makeWrapper];
        buildInputs = [pkgs.openssl];
        # The GitHub client needs CA certificates, even for the tests' local server.
        nativeCheckInputs = [pkgs.git pkgs.cacert];

        # nixpkgs forces system AWS-LC and libgit2; build the vendored ones.
        preBuild = ''
          unset AWS_LC_SYS_USE_SYSTEM LIBGIT2_NO_VENDOR
        '';

        postInstall = ''
          wrapProgram $out/bin/craft-builder \
            --prefix PATH : ${pkgs.lib.makeBinPath runtimeTools} \
            --suffix PATH : ${pkgs.lib.makeBinPath [pkgs.gh]} \
            --prefix PKG_CONFIG_PATH : ${alsaPkgConfig}
        '';

        meta.mainProgram = "craft-builder";
      };

    apps.${system}.default = {
      type = "app";
      program = "${self.packages.${system}.default}/bin/craft-builder";
    };

    devShells.${system}.default = pkgs.mkShell {
      name = "craft-builder";
      packages =
        runtimeTools
        ++ (with pkgs; [
          openssl
          gh
          # Rust
          rust-analyzer
          # Nix
          nixd
          alejandra
          # TOML
          tombi
          # justfiles
          just-lsp
          just
          # Markdown
          rumdl
          # Shell
          bash-language-server
          shellcheck
          shfmt
        ]);
      PKG_CONFIG_PATH = alsaPkgConfig;
    };

    formatter.${system} = pkgs.alejandra;
  };
}
