{
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";

  outputs =
    { nixpkgs, ... }:
    let
      pkgs = import nixpkgs {
        system = "x86_64-linux";
        # For RAR: 7zz then contains unRAR code, which has a licence of its own.
        config.allowUnfreePredicate = p: nixpkgs.lib.getName p == "7zz";
      };
      build = with pkgs; [ pkg-config cargo rustc clippy rustfmt rust-analyzer ];
      libs = with pkgs; [ gtk4 libadwaita wayland ];
      # With the free assembler: the default one is unfree too.
      backends = [ (pkgs._7zz.override { enableUnfree = true; useUasm = false; }) pkgs.libarchive pkgs.gnutar ];
    in
    {
      packages.x86_64-linux.default = pkgs.rustPlatform.buildRustPackage {
        pname = "eightzip";
        version = "0.1.0";
        src = pkgs.lib.fileset.toSource {
          root = ./.;
          fileset = pkgs.lib.fileset.unions [ ./Cargo.toml ./Cargo.lock ./src ./examples ./data ];
        };
        cargoLock.lockFile = ./Cargo.lock;
        nativeBuildInputs = with pkgs; [ pkg-config wrapGAppsHook4 glib ];
        buildInputs = libs;
        # The tests need FUSE, which the build sandbox lacks: tools/check.sh runs them.
        doCheck = false;
        postInstall = ''
          install -Dm644 data/*.gschema.xml -t $out/share/glib-2.0/schemas
          glib-compile-schemas $out/share/glib-2.0/schemas
          install -Dm644 data/*.desktop -t $out/share/applications
          install -Dm644 data/*.svg -t $out/share/icons/hicolor/scalable/apps
          install -Dm644 data/*.py -t $out/share/nautilus-python/extensions
        '';
        # fusermount3 must be the setuid wrapper, so it comes from the system PATH.
        preFixup = "gappsWrapperArgs+=(--prefix PATH : ${pkgs.lib.makeBinPath backends})";
        meta.mainProgram = "eightzip";
      };

      devShells.x86_64-linux = {
        default = pkgs.mkShell {
          packages = build ++ backends;
          buildInputs = libs;
          RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
        };
        # Headless compositor and the drop targets used by tools/e2e.
        e2e = pkgs.mkShell {
          packages = with pkgs; [ sway grim jq dbus bubblewrap nautilus thunar nemo kdePackages.dolphin adwaita-icon-theme ] ++ backends;
        };
      };
    };
}
