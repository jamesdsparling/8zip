{
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";

  outputs =
    { nixpkgs, ... }:
    let
      pkgs = nixpkgs.legacyPackages.x86_64-linux;
      build = with pkgs; [ pkg-config cargo rustc clippy rustfmt rust-analyzer ];
      libs = with pkgs; [ gtk4 libadwaita wayland ];
      backends = with pkgs; [ _7zz libarchive ];
    in
    {
      devShells.x86_64-linux = {
        default = pkgs.mkShell {
          packages = build ++ backends;
          buildInputs = libs;
          RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
        };
        # Headless compositor and the drop targets used by tools/e2e.
        e2e = pkgs.mkShell {
          packages = with pkgs; [ sway grim jq dbus nautilus thunar nemo kdePackages.dolphin adwaita-icon-theme ] ++ backends;
        };
      };
    };
}
