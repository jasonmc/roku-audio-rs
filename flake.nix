{
  description = "Low-latency Roku Private Listening daemon streaming directly into PipeWire";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      supportedSystems = [ "aarch64-linux" "x86_64-linux" ];
      eachSystem = f: nixpkgs.lib.genAttrs supportedSystems (system: f nixpkgs.legacyPackages.${system});

      mkPackage = pkgs:
        pkgs.rustPlatform.buildRustPackage {
          pname = "roku-audio";
          version = "0.1.0";

          src = pkgs.lib.cleanSource ./.;

          cargoLock = {
            lockFile = ./Cargo.lock;
          };

          nativeBuildInputs = [
            pkgs.pkg-config
            pkgs.rustPlatform.bindgenHook
          ];

          buildInputs = [
            pkgs.pipewire
            pkgs.libopus
          ];

          LIBCLANG_PATH = "${pkgs.libclang.lib}/lib";

          meta = with pkgs.lib; {
            description = "Roku Private Listening receiver streaming Opus RTP directly into PipeWire";
            license = licenses.mit;
            mainProgram = "roku-audio";
            platforms = supportedSystems;
          };
        };
    in
    {
      packages = eachSystem (pkgs: {
        default = mkPackage pkgs;
        roku-audio = mkPackage pkgs;
      });

      devShells = eachSystem (pkgs: {
        default = pkgs.mkShell {
          nativeBuildInputs = [
            pkgs.cargo
            pkgs.rustc
            pkgs.clippy
            pkgs.rustfmt
            pkgs.pkg-config
            pkgs.rustPlatform.bindgenHook
          ];

          buildInputs = [
            pkgs.pipewire
            pkgs.libopus
          ];

          LIBCLANG_PATH = "${pkgs.libclang.lib}/lib";
        };
      });

      checks = eachSystem (pkgs: {
        default = (mkPackage pkgs).overrideAttrs (old: {
          pname = "roku-audio-check";
          nativeBuildInputs = (old.nativeBuildInputs or [ ]) ++ [ pkgs.clippy ];
          doCheck = true;
          checkPhase = ''
            runHook preCheck
            cargo test --offline
            cargo clippy --offline --all-targets -- -D warnings
            runHook postCheck
          '';
        });
      });

      nixosModules.default = { config, lib, pkgs, ... }:
        let
          cfg = config.services.roku-audio;
        in
        {
          options.services.roku-audio = {
            enable = lib.mkEnableOption "Roku Private Listening PipeWire daemon";

            package = lib.mkOption {
              type = lib.types.package;
              default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
              description = "The roku-audio package to install and run.";
            };

            openFirewall = lib.mkOption {
              type = lib.types.bool;
              default = true;
              description = "Open UDP ports 6970 (RTP) and 6971 (RTCP) in the NixOS firewall.";
            };

            rokuIp = lib.mkOption {
              type = lib.types.nullOr lib.types.str;
              default = null;
              description = "IP address of the Roku device (uses SSDP discovery if null).";
            };

            syncDelayMs = lib.mkOption {
              type = lib.types.int;
              default = 120;
              description = "Audio/video sync delay in milliseconds advertised via RTCP VDLY.";
            };

            jitterMs = lib.mkOption {
              type = lib.types.int;
              default = 60;
              description = "Target jitter buffer depth in milliseconds.";
            };

            targetObject = lib.mkOption {
              type = lib.types.nullOr lib.types.str;
              default = null;
              description = "Optional PipeWire target node name (e.g. kodi_multiroom).";
            };

            extraArgs = lib.mkOption {
              type = lib.types.listOf lib.types.str;
              default = [ ];
              description = "Additional command-line arguments passed to roku-audio.";
            };
          };

          config = lib.mkIf cfg.enable {
            environment.systemPackages = [ cfg.package ];

            networking.firewall.allowedUDPPorts = lib.mkIf cfg.openFirewall [ 6970 6971 ];

            systemd.user.services.roku-audio = {
              description = "Roku Private Listening PipeWire Receiver";
              wantedBy = [ "default.target" ];
              after = [ "pipewire.service" "network-online.target" ];
              serviceConfig = {
                ExecStart = lib.concatStringsSep " " (
                  [ "${lib.getExe cfg.package}" ]
                  ++ lib.optionals (cfg.rokuIp != null) [ "--roku-ip" cfg.rokuIp ]
                  ++ [
                    "--sync-delay-ms" (toString cfg.syncDelayMs)
                    "--jitter-ms" (toString cfg.jitterMs)
                  ]
                  ++ lib.optionals (cfg.targetObject != null) [ "--target-object" cfg.targetObject ]
                  ++ cfg.extraArgs
                );
                Restart = "on-failure";
                RestartSec = "5s";
              };
            };
          };
        };
    };
}
