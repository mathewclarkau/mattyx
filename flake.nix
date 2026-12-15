{
  description = "mattyx (mtyx): pure-Rust agent-aware terminal multiplexer";

  inputs = {
    # Pinned to a specific nixos-unstable commit (2026-09-10) whose default
    # Rust is 1.97 (`rust = rust_1_97`, matching the AGENTS.md toolchain law
    # and the dtolnay/rust-toolchain@1.97.0 pin in release.yml).
    nixpkgs.url = "github:NixOS/nixpkgs/317f4cac2bc14319572ce85ca7016317758c695a";
  };

  outputs = { self, nixpkgs }:
    let
      inherit (nixpkgs) lib;
      supportedSystems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
        "x86_64-darwin"
      ];
      forAllSystems = lib.genAttrs supportedSystems;

      mkMattyx = pkgs:
        let
          # Version comes from the release tag only (AGENTS.md / issue #71).
          mtyxVersion =
            let
              raw = builtins.getEnv "MTYX_VERSION";
              stripped = if lib.hasPrefix "v" raw then builtins.substring 1 (-1) raw else raw;
            in
            if raw == "" then
              builtins.abort ''
                mattyx flake: cannot determine the mtyx version.
                The version must come from the release tag (issue #71), never
                from the Cargo.toml manifest floor, and the flake cannot
                discover the tag on its own under pure evaluation. Set
                MTYX_VERSION to the version being built — typically from a
                real describe of the tree:
                    MTYX_VERSION="$(git describe --tags --match 'v[0-9]*')" nix build --impure .#mtyx
                (a leading "v" is stripped; --impure is required so the
                flake can read the environment).''
            else if builtins.match "[0-9]+\\.[0-9]+\\.[0-9]+.*" stripped == null then
              builtins.abort ''
                mattyx flake: MTYX_VERSION '${raw}' does not look like a
                release version (expected X.Y.Z, optionally with a real
                git-describe suffix such as X.Y.Z-3-g1a2b3c4).''
            else stripped;
          rustPlatform = pkgs.rustPackages_1_97.rustPlatform;
        in
        rustPlatform.buildRustPackage {
          pname = "mtyx";
          version = mtyxVersion;

          src = builtins.path { path = ./.; name = "source"; };
          sourceRoot = "source/mux";

          cargoLock = {
            lockFile = ./mux/Cargo.lock;
          };

          buildAndTestSubdir = "crates/mux-tui";

          MTYX_VERSION = mtyxVersion;

          # Integration tests spawn PTYs/sockets that are tested in CI outside
          # the restricted Nix build sandbox.
          doCheck = false;

          meta = with lib; {
            description = "Pure-Rust agent-aware terminal multiplexer";
            homepage = "https://github.com/mathewclarkau/mattyx";
            license = licenses.gpl3Plus;
            mainProgram = "mtyx";
            platforms = supportedSystems;
          };
        };
    in
    {
      overlays.default = final: prev: {
        mtyx = mkMattyx final;
        mattyx = final.mtyx;
      };

      packages = forAllSystems (system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          pkg = mkMattyx pkgs;
        in
        {
          default = pkg;
          mtyx = pkg;
          mattyx = pkg;
        }
      );

      apps = forAllSystems (system: {
        default = {
          type = "app";
          program = "${self.packages.${system}.mtyx}/bin/mtyx";
        };
        mtyx = {
          type = "app";
          program = "${self.packages.${system}.mtyx}/bin/mtyx";
        };
      });
    };
}
