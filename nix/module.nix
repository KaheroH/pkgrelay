# NixOS module: runs `pkgrelay serve` as a system service.
#
#   services.pkgrelay = {
#     enable = true;
#     tuiUsers = [ "kaheroh" ];
#     credentials.gs = "/run/secrets/gitlab-gs-token";   # sops-nix / agenix / a root-only file
#     settings = {
#       upstream = [ { name = "gs"; kind = "gitlab"; host = "gitlab.example.com"; token.credential = "gs"; } ];
#       go.route = [ { prefix = "gitlab.example.com/"; upstream = "gs"; } ];
#     };
#   };
self:
{ config, lib, pkgs, ... }:
let
  cfg = config.services.pkgrelay;
  toml = pkgs.formats.toml { };
  configFile = toml.generate "pkgrelay.toml" cfg.settings;
in
{
  options.services.pkgrelay = {
    enable = lib.mkEnableOption "pkgrelay, a package proxy for private forges";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "pkgrelay.packages.\${system}.default";
      description = "The pkgrelay package.";
    };

    settings = lib.mkOption {
      type = toml.type;
      default = { };
      description = ''
        Contents of pkgrelay.toml (see examples/pkgrelay.toml). `socket`, `cache_dir` and
        `log_dir` default to /run/pkgrelay, /var/cache/pkgrelay and /var/log/pkgrelay.
      '';
    };

    credentials = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
      example = { gs = "/run/secrets/gitlab-gs-token"; };
      description = ''
        Token files passed to the unit with LoadCredential=, readable only by the service.
        Reference one from an upstream as `token.credential = "<name>"`. systemd copies them at
        start, so restart the unit after rotating a token.
      '';
    };

    tuiUsers = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      description = "Users added to the pkgrelay group, which may connect `pkgrelay tui` to the control socket.";
    };
  };

  config = lib.mkIf cfg.enable {
    users.users.pkgrelay = {
      isSystemUser = true;
      group = "pkgrelay";
    };
    users.groups.pkgrelay.members = cfg.tuiUsers;

    environment.systemPackages = [ cfg.package ];

    systemd.services.pkgrelay = {
      description = "pkgrelay package proxy";
      wantedBy = [ "multi-user.target" ];
      wants = [ "network-online.target" ];
      after = [ "network-online.target" ];
      restartTriggers = [ configFile ];
      environment.PKGRELAY_LOG = lib.mkDefault "info,pkgrelay=debug";
      serviceConfig = {
        ExecStart = "${lib.getExe cfg.package} serve --config ${configFile}";
        User = "pkgrelay";
        Group = "pkgrelay";
        RuntimeDirectory = "pkgrelay";
        RuntimeDirectoryMode = "0750";
        CacheDirectory = "pkgrelay";
        LogsDirectory = "pkgrelay";
        StateDirectory = "pkgrelay";
        LoadCredential = lib.mapAttrsToList (name: path: "${name}:${path}") cfg.credentials;
        Restart = "on-failure";
        RestartSec = 5;

        NoNewPrivileges = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        PrivateDevices = true;
        ProtectKernelTunables = true;
        ProtectKernelModules = true;
        ProtectControlGroups = true;
        RestrictAddressFamilies = [ "AF_INET" "AF_INET6" "AF_UNIX" ];
        RestrictNamespaces = true;
        LockPersonality = true;
        MemoryDenyWriteExecute = true;
        SystemCallArchitectures = "native";
        UMask = "0027";
      };
    };
  };
}
