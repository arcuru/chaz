{
  config,
  lib,
  pkgs,
  ...
}:
with lib; let
  cfg = config.services.chaz;
  yamlFormat = pkgs.formats.yaml {};
in {
  options.services.chaz = {
    enable = mkEnableOption "chaz service";
    package = mkOption {
      type = types.package;
      default = pkgs.chaz;
      example = literalExample "pkgs.chaz";
      description = "Package for the chaz service.";
    };
    settings = mkOption {
      inherit (yamlFormat) type;
      default = {};
      example = literalExpression ''
        {
          execution = "executor";
          eidetica = {
            connection = "sqlite:///absolute/path/to/state/eidetica.db";
            login.username = "chaz";
          };
        }
      '';
      description = ''
        Chaz settings rendered as YAML in the Nix store, where other users
        on the system can read them. Do not put private settings or credentials
        here, including `eidetica.login.password` and literal API keys.

        The example shows only the non-secret fields required to connect to
        Eidetica. Chaz also requires a literal, non-empty login password, and
        this module cannot load a separate private config. Leave the service
        disabled and use `chaz --config` with a private runtime file as shown in
        [Getting Started](https://github.com/arcuru/chaz/blob/main/docs/src/user_guide/getting_started.md#provision-a-local-store).
      '';
    };
  };
  config = mkIf cfg.enable {
    systemd.user.services.chaz = {
      Unit = {
        Description = "chaz Service";
        After = ["network-online.target"];
      };

      Service = {
        Environment = "RUST_LOG=error";
        ExecStart = "${cfg.package}/bin/chaz --config ${yamlFormat.generate "config.yml" cfg.settings}";
        Restart = "always";
      };

      Install.WantedBy = ["default.target"];
    };
  };
}
