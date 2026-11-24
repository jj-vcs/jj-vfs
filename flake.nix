{
  # Development shell for jj-vfs, for the developers who use Nix.
  #
  #   nix develop          # or, with direnv: echo 'use flake' > .envrc && direnv allow
  #   cargo build
  #   cargo fmt --all      # nightly rustfmt, as in CI
  #
  # The Rust toolchain comes from rust-toolchain.toml, as it does for rustup
  # users: the latest stable release in flake.lock. Run `nix flake update` to
  # move to a newer one.
  description = "jj-vfs: FUSE virtual filesystem for jj, development shell";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = {
    nixpkgs,
    rust-overlay,
    ...
  }: let
    systems = ["x86_64-linux" "aarch64-linux"];
    forAllSystems = f:
      nixpkgs.lib.genAttrs systems (system:
        f (import nixpkgs {
          inherit system;
          overlays = [(import rust-overlay)];
        }));
  in {
    devShells = forAllSystems (pkgs: let
      # Everything rust-toolchain.toml asks for, plus the sources and
      # rust-analyzer for editors.
      toolchain = (builtins.fromTOML (builtins.readFile ./rust-toolchain.toml)).toolchain;
      rust = pkgs.rust-bin.fromRustupToolchain (toolchain
        // {
          components = (toolchain.components or []) ++ ["rust-src" "rust-analyzer"];
        });

      # rustfmt.toml uses options that only nightly rustfmt applies, and CI
      # checks with cargo +nightly fmt. Listed before the stable toolchain so
      # that rustfmt and cargo-fmt resolve to it; RUSTFMT also covers a
      # cargo-fmt found in ~/.cargo/bin, which cargo searches before PATH.
      rustfmtNightly = pkgs.rust-bin.selectLatestNightlyWith (t: t.rustfmt);
    in {
      default = pkgs.mkShell {
        packages = [
          rustfmtNightly
          rust
          pkgs.cargo-nextest
          pkgs.git # for git in a pure (nix develop -i) shell
        ];

        RUSTFMT = "${rustfmtNightly}/bin/rustfmt";

        # Mounting needs fusermount3 from the system (setuid on NixOS:
        # programs.fuse), so it is not provided here.
      };
    });
  };
}
