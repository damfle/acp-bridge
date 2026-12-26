{
  description = "ACP stdio/WebSocket/HTTP-SSE transport bridge for any ACP agent";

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
          cargoHash = "sha256-v5q+MXhOgumFbjYE1jOpTzayX2uUoom5KUGWTff4Ots=";

          # No Cargo.lock is committed (repo policy: pin via manifest
          # constraints only). Generate it inside the vendor fixed-output
          # derivation, which is the one place with network access; the
          # cargo setup hook then copies it into the build tree.
          postUnpack = ''
            ( cd "$sourceRoot" && cargo generate-lockfile )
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

          meta = with pkgs.lib; {
            description = "ACP stdio/WebSocket/HTTP-SSE transport bridge for any ACP agent";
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
          meta.description = "ACP stdio/WebSocket/HTTP-SSE transport bridge for any ACP agent";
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
