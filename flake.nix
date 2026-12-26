{
  description = "rust-code-mcp - Native Rust hypergraph, hybrid search & verified-edit MCP server";

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";
    rust-overlay.url = "github:oxalica/rust-overlay";
    mcp-servers-nix.url = "github:natsukium/mcp-servers-nix";
  };

  outputs =
    {
      nixpkgs,
      rust-overlay,
      ...
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
        "x86_64-darwin"
      ];
      overlays = [ rust-overlay.overlays.default ];

      mkDefaultShell =
        system:
        let
          pkgs = import nixpkgs {
            inherit system overlays;
          };
          isLinux = pkgs.stdenv.isLinux;
          rustToolchain = pkgs.rust-bin.nightly.latest.default.override {
            extensions = [
              "rust-src"
              "rust-analyzer"
            ];
          };
          ortExt = if isLinux then "so" else "dylib";
          ortDylibPath = "${pkgs.onnxruntime}/lib/libonnxruntime.${ortExt}";
          libPath = pkgs.lib.concatStringsSep ":" (
            [
              "${pkgs.onnxruntime}/lib"
            ]
            ++ pkgs.lib.optionals isLinux [
              "${pkgs.stdenv.cc.cc.lib}/lib"
            ]
          );
        in
        pkgs.mkShell (
          {
            name = "rust-code-mcp";

            buildInputs =
              with pkgs;
              [
                rustToolchain
                cargo-nextest
                clang
                libclang
                gnumake
                cmake
                pkg-config
                openssl
                sqlite
                onnxruntime
                jq
              ]
              ++ pkgs.lib.optionals isLinux [
                llvmPackages.bintools
                mold
              ];

            LIBCLANG_PATH = "${pkgs.llvmPackages_latest.libclang.lib}/lib";
            ORT_DYLIB_PATH = ortDylibPath;

            shellHook = ''
              echo "rust-code-mcp dev shell (offline local-cpu-small ONNX default + custom remote profiles)"
              echo "  build:     cargo build --release --locked -p rust-code-mcp -p rmc-cli"
              echo "  with edit: cargo build --release --locked -p rust-code-mcp --features rust-edit"
              echo "  profiles:  ~/.config/rust-code-mcp/embedding_profiles.toml (openrouter / openai-compatible)"
            '';
          }
          // (
            if isLinux then
              { LD_LIBRARY_PATH = libPath; }
            else
              { DYLD_FALLBACK_LIBRARY_PATH = libPath; }
          )
        );

      mkCudaShell =
        let
          system = "x86_64-linux";
          pkgs = import nixpkgs {
            inherit system overlays;
            config = {
              allowUnfree = true;
              cudaSupport = true;
            };
          };
          rustToolchain = pkgs.rust-bin.nightly.latest.default.override {
            extensions = [
              "rust-src"
              "rust-analyzer"
            ];
          };
          ortDylibPath = "${pkgs.onnxruntime}/lib/libonnxruntime.so";
          ldLibraryPath = pkgs.lib.concatStringsSep ":" [
            "${pkgs.onnxruntime}/lib"
            "/run/opengl-driver/lib"
            "${pkgs.cudaPackages.cudatoolkit}/lib"
            "${pkgs.cudaPackages.cuda_cudart}/lib"
            "${pkgs.cudaPackages.libcublas}/lib"
            "${pkgs.cudaPackages.cudnn.lib}/lib"
            "${pkgs.stdenv.cc.cc.lib}/lib"
          ];
        in
        pkgs.mkShell {
          name = "rust-code-mcp-cuda";

          buildInputs = with pkgs; [
            rustToolchain
            cargo-nextest
            clang
            llvmPackages.bintools
            libclang
            gnumake
            cmake
            pkg-config
            openssl
            sqlite
            mold
            onnxruntime
            cudaPackages.cudatoolkit
            cudaPackages.cuda_cudart
            cudaPackages.libcublas
            cudaPackages.cudnn
            jq
          ];

          LIBCLANG_PATH = "${pkgs.llvmPackages_latest.libclang.lib}/lib";
          CUDA_HOME = "${pkgs.cudaPackages.cudatoolkit}";
          CUDA_PATH = "${pkgs.cudaPackages.cudatoolkit}";
          ORT_DYLIB_PATH = ortDylibPath;
          LD_LIBRARY_PATH = ldLibraryPath;

          shellHook = ''
            export PATH="${pkgs.cudaPackages.cudatoolkit}/bin:$PATH"
            echo "rust-code-mcp dev shell (NVIDIA CUDA + ONNX)"
            echo "  build: cargo build --release --locked -p rust-code-mcp --features local-cuda"
          '';
        };
    in
    {
      devShells = nixpkgs.lib.genAttrs systems (
        system:
        {
          default = mkDefaultShell system;
        }
        // nixpkgs.lib.optionalAttrs (system == "x86_64-linux") {
          cuda = mkCudaShell;
        }
      );
    };
}
