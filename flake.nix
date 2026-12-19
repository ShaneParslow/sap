{
  # The host tools sap's own tools are built with, as a development shell.
  #
  # Rust comes from rustup (rust-toolchain.toml), and sap itself builds and
  # boots under the system's plain QEMU without this shell. The shell is for
  # toolchain/build.sh (CHERI LLVM, CHERI QEMU, OpenSBI, xfel) and
  # tools/board/. Enter it with a profile, so the libraries the built tools
  # link against stay GC roots:
  #
  #   nix develop --profile .nix/dev
  #
  # After updating flake.lock, rebuild toolchain/out/ in the new shell: the
  # binaries there carry rpaths into the old store paths.
  description = "sap: host tools for building the toolchain";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { nixpkgs, ... }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};

      # nix develop's linker wrapper adds no rpaths for the shell's
      # libraries, so a binary linked here couldn't find them outside it.
      # Give every link an rpath to each store library directory the shell
      # puts on the search path, propagated ones included (QEMU's configure
      # finds and uses some of those).
      rpathHook = ''
        declare -A sap_rpath_seen
        for flag in $NIX_LDFLAGS; do
          case $flag in
            -L/nix/store/*)
              dir=''${flag#-L}
              if [ -z "''${sap_rpath_seen[$dir]:-}" ]; then
                sap_rpath_seen[$dir]=1
                NIX_LDFLAGS="$NIX_LDFLAGS -rpath $dir"
              fi
              ;;
          esac
        done
        unset sap_rpath_seen dir flag
        export NIX_LDFLAGS
      '';
    in
    {
      devShells.${system}.default = pkgs.mkShell {
        packages = with pkgs; [
          # toolchain/build.sh llvm
          cmake
          ninja
          clang
          lld
          python3

          # toolchain/build.sh qemu (QEMU 7.1 brings its own meson)
          pkg-config
          glib
          pixman
          dtc
          zlib
          flex
          bison
          patchelf

          # toolchain/build.sh xfel
          libusb1

          # tools/board/d1 without toolchain/out/llvm (llvm-objcopy, llvm-ar)
          llvm
        ];

        shellHook = rpathHook;
      };
    };
}
