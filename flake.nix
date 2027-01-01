{
  description = "ACP stdio/WebSocket transport bridge for any ACP agent";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/1d060086d60cb76a40cf37109f979d88a5bd6396";
    flake-utils.url = "github:numtide/flake-utils/b7a79d3fea1e214f6d668d521cecec0c01e26544";
  };

  outputs = { self, nixpkgs, flake-utils }:
    flake-utils.lib.eachSystem [ "x86_64-linux" "aarch64-linux" "riscv64-linux" ] (system:
      let
        pkgs = import nixpkgs {
          inherit system;
        };

        acp-bridge = pkgs.rustPlatform.buildRustPackage {
          pname = "acp-bridge";
          # Single source of truth: the version in Cargo.toml.
          version = (pkgs.lib.importTOML ./Cargo.toml).package.version;

          src = ./.;
          cargoHash = "sha256-G9/JA/yjB5HAs5A7evOZaqXQpMT1mH/orDSLFpmF9xI=";

          # No Cargo.lock is committed (repo policy: pin via manifest
          # constraints only). This hook runs in two derivations, both with
          # cwd outside the source root:
          # - the vendor fixed-output derivation (network access): generate
          #   the lockfile, which fetch-cargo-vendor then vendors;
          # - the main build (no network): copy the lockfile the vendor
          #   derivation produced, so the cargo setup hook's consistency
          #   check passes offline.
          postUnpack = ''
            if [ -n "''${cargoDeps:-}" ]; then
              cp "$cargoDeps/Cargo.lock" "$sourceRoot/Cargo.lock"
              # cp preserves the store's read-only mode; cargo must be able
              # to rewrite the lockfile during the offline build.
              chmod u+w "$sourceRoot/Cargo.lock"
            else
              ( cd "$sourceRoot" && cargo generate-lockfile )
            fi
          '';
          depsExtraArgs = {
            nativeBuildInputs = [ pkgs.cargo ];
            SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
          };

          # TLS is rustls (aws-lc-rs): no openssl/pkg-config needed; the
          # aws-lc-sys C build needs cmake and perl (cc comes from stdenv).
          nativeBuildInputs = with pkgs; [
            cmake
            perl
          ];

          # The OTLP exporter's reqwest/rusrles backend loads the OS trust
          # store when the HTTP client is built (even for http:// endpoints,
          # and it errors when no roots are found); provide a bundle so the
          # telemetry export tests can run in the network-less sandbox.
          SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";

          meta = with pkgs.lib; {
            description = "ACP stdio/WebSocket transport bridge for any ACP agent";
            license = licenses.isc;
            mainProgram = "acp-bridge";
          };
        };
      in
      {
        packages = {
          default = acp-bridge;
          acp-bridge = acp-bridge;
        };

        apps.default = {
          type = "app";
          program = "${acp-bridge}/bin/acp-bridge";
          meta.description = "ACP stdio/WebSocket transport bridge for any ACP agent";
        };

        devShells.default = pkgs.mkShell {
          nativeBuildInputs = with pkgs; [
            rustc
            cargo
            rustfmt
            clippy
            rust-analyzer
            cargo-nextest
            cargo-audit
          ];

          RUST_BACKTRACE = 1;
        };

        checks = {
          build = acp-bridge;
        };
      }
    );
}
