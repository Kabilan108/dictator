{ self }:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.dictator;
  settingsFormat = pkgs.formats.json { };
  displayPackages =
    if cfg.displayServer == "x11" then
      [
        pkgs.xclip
        pkgs.xdotool
      ]
    else if cfg.displayServer == "wayland" then
      [
        pkgs.wl-clipboard
        pkgs.coreutils
        pkgs.wtype
      ]
    else
      [
        pkgs.xclip
        pkgs.xdotool
        pkgs.wl-clipboard
        pkgs.coreutils
        pkgs.wtype
      ];
  pathPackages = displayPackages ++ [ pkgs.pulseaudio ] ++ cfg.extraPathPackages;
  defaultPassEnvironment = [
    "DISPLAY"
    "XAUTHORITY"
    "DBUS_SESSION_BUS_ADDRESS"
    "WAYLAND_DISPLAY"
    "XDG_RUNTIME_DIR"
    "NIRI_SOCKET"
  ];
  # Capture runs without the daemon, so either one writes config.json.
  anyEnabled = cfg.enable || cfg.capture.enable;
  captureSettings = lib.optionalAttrs (cfg.capture.enable && cfg.capture.settings != { }) {
    capture = cfg.capture.settings;
  };
  settings =
    if cfg.settings != null then
      lib.recursiveUpdate cfg.settings captureSettings
    else if captureSettings != { } then
      captureSettings
    else
      null;
  configSource =
    if cfg.configFile != null then
      cfg.configFile
    else if settings != null then
      settingsFormat.generate "dictator-config.json" settings
    else
      null;
  extraArgs = lib.escapeShellArgs cfg.extraArgs;
  xdgRoot = variable: fallback: cfg.environment.${variable} or fallback;
  configRoot = xdgRoot "XDG_CONFIG_HOME" config.xdg.configHome;
  dataRoot = xdgRoot "XDG_DATA_HOME" config.xdg.dataHome;
  stateRoot = xdgRoot "XDG_STATE_HOME" config.xdg.stateHome;
  writableAppDirectories = [
    "${configRoot}/dictator"
    "${dataRoot}/dictator"
    "${stateRoot}/dictator"
  ];
  prepareWritableAppDirectories = lib.escapeShellArgs writableAppDirectories;
  cleanupModelDir = lib.optionalAttrs (cfg.cleanupModel != null) {
    DICTATOR_CLEANUP_MODEL_DIR = "${cfg.cleanupModel}";
  };
  serviceEnvironment = {
    XDG_CONFIG_HOME = configRoot;
    XDG_DATA_HOME = dataRoot;
    XDG_STATE_HOME = stateRoot;
  }
  // cleanupModelDir
  // cfg.environment;
  captureConfig = lib.optionalAttrs (cfg.capture.configFile != null) {
    DICTATOR_CAPTURE_CONFIG = toString cfg.capture.configFile;
  };
  # The publish and meeting commands are the user's own programs, so their
  # profiles are searched after the packages capture itself needs.
  capturePath = lib.concatStringsSep ":" [
    (lib.makeBinPath (
      [
        pkgs.pulseaudio
        pkgs.xdg-utils
        pkgs.systemd
      ]
      ++ cfg.capture.extraPathPackages
    ))
    "${config.home.homeDirectory}/bin"
    "${config.home.profileDirectory}/bin"
    "/run/current-system/sw/bin"
    "/usr/bin"
    "/bin"
  ];
in
{
  options.services.dictator = {
    enable = lib.mkEnableOption "Dictator voice typing daemon";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.system}.default;
      defaultText = "dictator.packages.${pkgs.system}.default";
      description = "Dictator package to use.";
    };

    gui = {
      enable = lib.mkEnableOption "Dictator desktop application";
      package = lib.mkOption {
        type = lib.types.package;
        default = self.packages.${pkgs.system}.gui;
        defaultText = "dictator.packages.${pkgs.system}.gui";
        description = "Package providing dictator-gui.";
      };
    };

    osd = {
      enable = lib.mkEnableOption "the dictation overlay (dictator-osd) in the graphical session, alongside the daemon";
      package = lib.mkOption {
        type = lib.types.package;
        default = cfg.gui.package;
        defaultText = "config.services.dictator.gui.package";
        description = "Package providing dictator-osd.";
      };
      placement = lib.mkOption {
        type = lib.types.enum [
          "floating"
          "bottom"
          "top"
        ];
        default = "floating";
        description = ''
          Where the overlay shows: a capsule floating above the bottom edge, or
          attached to the bottom or top edge.
        '';
      };
      extraArgs = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        example = [
          "--theme"
          "dark"
        ];
        description = "Extra arguments passed to `dictator-osd`.";
      };
    };

    capture = {
      enable = lib.mkEnableOption null // {
        description = ''
          Whether to enable the screen capture service (`dictator-capture`) in
          the graphical session. It does not need the dictation daemon:
          `services.dictator.enable` may stay false.

          Bind its commands in niri, for example:

          ```kdl
          binds {
              Mod+Shift+A { spawn "dictator-capture" "start"; }
              Mod+Shift+W { spawn "dictator-capture" "start" "--target" "window"; }
              Mod+Shift+R { spawn "dictator-capture" "start" "--preset" "record" "--target" "monitor"; }
              Mod+Shift+M { spawn "dictator-capture" "start" "--preset" "meeting" "--target" "monitor"; }
              Mod+Shift+S { spawn "dictator-capture" "stop"; }
              Mod+Shift+P { spawn "dictator-capture" "toggle-pause"; }
              Mod+Shift+D { spawn "dictator-capture" "draw"; }
              Mod+Shift+X { spawn "dictator-capture" "cancel"; }
          }
          ```

          The draw key, clicks and shown keys are read from /dev/input, which
          needs the user in the `input` group. Without it recordings work, but
          only `dictator-capture draw` turns the pen on.
        '';
      };
      package = lib.mkOption {
        type = lib.types.package;
        default = cfg.gui.package;
        defaultText = "config.services.dictator.gui.package";
        description = "Package providing dictator-capture.";
      };
      settings = lib.mkOption {
        type = lib.types.submodule {
          freeformType = settingsFormat.type;
        };
        default = { };
        example = lib.literalExpression ''
          {
            directory = "~/media/recordings";
            draw_key = "leftalt";
            drawing_keys.pin = "n";
            ink_hold_ms = 2000;
            keys = "shortcuts";
            fps = 60;
            meeting_command = [
              "meeting-minutes" "enqueue"
              "--recording" "{recording}"
              "--started-at" "{started_at}"
              "--duration-seconds" "{duration_seconds}"
              "--audio-tracks" "{audio_tracks}"
            ];
            publish_command = [ "publish-helper" "{recording}" ];
          }
        '';
        description = ''
          Written as `capture` in config.json. The desktop app's Settings
          override these in $XDG_CONFIG_HOME/dictator/runtime.json, so the
          meeting and publish commands can be changed without a rebuild.

          `draw_key` is a key that types nothing, by its evdev name.
          `drawing_keys` gives a letter or digit to `pen`, `pin`, `arrow`,
          `rectangle`, `undo`, `clear`, `red`, `yellow`, `green`, `blue` or
          `white`; those left out keep their usual keys. `ink_hold_ms` is how
          long a drawing stays before it fades, 650 unless set.

          Commands are argument lists, run without a shell. `{recording}`,
          `{title}`, `{bundle}`, `{started_at}`, `{duration_seconds}` and
          `{audio_tracks}` are replaced inside each argument.
        '';
      };
      configFile = lib.mkOption {
        type = lib.types.nullOr (lib.types.either lib.types.path lib.types.str);
        default = null;
        description = ''
          A config.json for capture alone, holding its `capture` settings and
          the transcription providers. By default capture reads the one that
          `services.dictator.settings` or `configFile` writes. Without any
          usable provider it records without a transcript.
        '';
      };
      environmentFile = lib.mkOption {
        type = lib.types.nullOr (lib.types.either lib.types.path lib.types.str);
        default = cfg.environmentFile;
        defaultText = "config.services.dictator.environmentFile";
        description = ''
          Systemd EnvironmentFile holding the provider keys that config.json
          refers to as `''${env:NAME}`.
        '';
      };
      extraPathPackages = lib.mkOption {
        type = lib.types.listOf lib.types.package;
        default = [ ];
        description = "Packages the publish and meeting commands need on PATH.";
      };
      logLevel = lib.mkOption {
        type = lib.types.str;
        default = "INFO";
        description = "Log level passed to the capture service (DEBUG, INFO, WARN, ERROR).";
      };
    };

    displayServer = lib.mkOption {
      type = lib.types.enum [
        "x11"
        "wayland"
        "auto"
      ];
      default = "auto";
      description = "Clipboard/typing backend selection used to set default runtime deps and environment.";
    };

    logLevel = lib.mkOption {
      type = lib.types.str;
      default = "INFO";
      description = "Log level passed to the daemon (DEBUG, INFO, WARN, ERROR).";
    };

    extraArgs = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      description = "Extra arguments passed to `dictator daemon`.";
    };

    settings = lib.mkOption {
      type = lib.types.nullOr settingsFormat.type;
      default = null;
      description = ''
        Configuration for Dictator written to config.json. Provider entries pass
        through as written, including `send_vocabulary` (sends the glossary in
        $XDG_DATA_HOME/dictator/glossary.json to providers that accept it) and
        `live_preview` (streams rolling 15 s previews to `<endpoint>/preview`
        for `dictator-osd`; both default to false).
        `api.active_provider` is the default provider; `dictator provider use`
        switches the running daemon to another configured provider and saves
        the choice in $XDG_CONFIG_HOME/dictator/runtime.json, without a rebuild.
        `cleanup.enabled` (default true) and `cleanup.style` ("prose",
        "casual" or "notes") are on-device transcript cleanup's defaults;
        the desktop app's switches override them in the same runtime.json.
      '';
      example = {
        enable_osd = true;
        notifications = "errors_only";
        api = {
          active_provider = "openai";
          timeout = 60;
          providers = {
            openai = {
              endpoint = "https://api.openai.com/v1/audio/transcriptions";
              key = "sk-...";
              model = "gpt-4o-transcribe";
            };
          };
        };
        audio = {
          sample_rate = 16000;
          channels = 1;
          bit_depth = 16;
          frames_per_block = 1024;
          max_duration_min = 5;
        };
      };
    };

    cleanupModel = lib.mkOption {
      type = lib.types.nullOr lib.types.package;
      default = self.packages.${pkgs.system}.cleanup-model;
      defaultText = "dictator.packages.${pkgs.system}.cleanup-model";
      description = ''
        The Hex Cleanup Tagger v3.1 bundle that transcript cleanup reads,
        passed to the daemon and the session as DICTATOR_CLEANUP_MODEL_DIR.
        Set to null to place the model yourself (`cleanup.model_dir` in
        settings, or $XDG_DATA_HOME/dictator/models/cleanup-v3); until it is
        there, transcripts are pasted as heard.
      '';
    };

    configFile = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      description = "Path to an existing Dictator config.json. If set, settings are ignored.";
    };

    extraPathPackages = lib.mkOption {
      type = lib.types.listOf lib.types.package;
      default = [ ];
      description = "Extra packages added to PATH for the Dictator service.";
    };

    extraPackages = lib.mkOption {
      type = lib.types.listOf lib.types.package;
      default = [ ];
      description = "Extra packages installed alongside Dictator.";
    };

    environment = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
      description = "Environment variables for the Dictator user service.";
    };

    environmentFile = lib.mkOption {
      type = lib.types.nullOr (lib.types.either lib.types.path lib.types.str);
      default = null;
      description = "Path or systemd EnvironmentFile string for the Dictator user service.";
    };

    passEnvironment = lib.mkOption {
      type = lib.types.nullOr (lib.types.listOf lib.types.str);
      default = null;
      description = "Environment variables to pass through from the user session.";
    };
  };

  config = lib.mkMerge [
    (lib.mkIf anyEnabled {
      assertions = [
        {
          assertion = !(cfg.settings != null && cfg.configFile != null);
          message = "services.dictator: set only one of settings or configFile.";
        }
        {
          assertion = cfg.enable -> configSource != null;
          message = "services.dictator: set settings or configFile when enabling the service.";
        }
        {
          assertion = captureSettings != { } -> cfg.configFile == null && cfg.capture.configFile == null;
          message = "services.dictator.capture.settings: a configFile is used as it is; put `capture` in that file instead.";
        }
        {
          assertion = lib.all (path: lib.hasPrefix "/" path) [
            configRoot
            dataRoot
            stateRoot
          ];
          message = "services.dictator: XDG config, data, and state roots must be absolute paths.";
        }
        {
          assertion =
            configRoot == config.home.homeDirectory || lib.hasPrefix "${config.home.homeDirectory}/" configRoot;
          message = "services.dictator: XDG_CONFIG_HOME must be within home.homeDirectory so Home Manager can manage config.json.";
        }
      ];

      home.file."${configRoot}/dictator/config.json" = lib.mkIf (configSource != null) {
        source = configSource;
      };
    })

    (lib.mkIf cfg.enable {
      home.packages = [
        cfg.package
      ]
      ++ lib.optional cfg.gui.enable cfg.gui.package
      ++ pathPackages
      ++ cfg.extraPackages;

      # `dictator retry` and the desktop app find the model the daemon uses.
      home.sessionVariables = lib.optionalAttrs (serviceEnvironment ? DICTATOR_CLEANUP_MODEL_DIR) {
        DICTATOR_CLEANUP_MODEL_DIR = lib.mkDefault serviceEnvironment.DICTATOR_CLEANUP_MODEL_DIR;
      };

      systemd.user.services.dictator = {
        Unit = {
          Description = "Dictator voice typing daemon";
          Documentation = "https://github.com/kabilan108/dictator";
          After = [
            "graphical-session.target"
            "sound.target"
          ];
        };
        Service = {
          ExecStart =
            "${lib.getExe cfg.package} daemon --log-level ${lib.escapeShellArg cfg.logLevel}"
            + lib.optionalString (cfg.extraArgs != [ ]) " ${extraArgs}";
          Restart = "on-failure";
          RestartSec = 5;
          ExecStartPre = "+${lib.getExe' pkgs.coreutils "install"} -d -m 0700 ${prepareWritableAppDirectories}";
          UMask = "0077";
          ProtectHome = "read-only";
          ReadOnlyPaths = [ config.home.homeDirectory ];
          ReadWritePaths = writableAppDirectories;
          RuntimeDirectory = "dictator";
          RuntimeDirectoryMode = "0700";
          # The capture service keeps its socket there too, and systemd would
          # delete the directory whenever the daemon stops.
          RuntimeDirectoryPreserve = true;
          Environment = [
            "PATH=${lib.makeBinPath pathPackages}"
          ]
          ++ lib.mapAttrsToList (name: value: "${name}=${value}") serviceEnvironment;
          EnvironmentFile = lib.optional (cfg.environmentFile != null) cfg.environmentFile;
          PassEnvironment =
            if cfg.passEnvironment != null then cfg.passEnvironment else defaultPassEnvironment;
        };
        Install = {
          WantedBy = [ "default.target" ];
        };
      };

      warnings = lib.optional (cfg.osd.enable && (cfg.settings.enable_osd or true) == false) ''
        services.dictator.osd is enabled, but services.dictator.settings.enable_osd
        is false, so the daemon publishes nothing for the overlay to show.
      '';

      # The overlay draws on the compositor's Wayland socket with the GPU and
      # only reads the daemon's OSD socket, so it runs unsandboxed in the
      # graphical session. It reconnects whenever the daemon restarts.
      systemd.user.services.dictator-osd = lib.mkIf cfg.osd.enable {
        Unit = {
          Description = "Dictator dictation overlay";
          Documentation = "https://github.com/kabilan108/dictator";
          PartOf = [ "graphical-session.target" ];
          After = [ "graphical-session.target" ];
        };
        Service = {
          ExecStart =
            "${lib.getExe' cfg.osd.package "dictator-osd"} --placement ${cfg.osd.placement}"
            + lib.optionalString (cfg.osd.extraArgs != [ ]) " ${lib.escapeShellArgs cfg.osd.extraArgs}";
          Restart = "on-failure";
          RestartSec = 2;
        };
        Install = {
          WantedBy = [ "graphical-session.target" ];
        };
      };
    })

    (lib.mkIf cfg.capture.enable {
      home.packages = [ cfg.capture.package ];

      # The desktop app edits the settings of the file the service reads.
      home.sessionVariables = captureConfig;

      # It records whatever the session shows and runs the user's own commands,
      # so it is not sandboxed.
      systemd.user.services.dictator-capture = {
        Unit = {
          Description = "Dictator screen capture";
          Documentation = "https://github.com/kabilan108/dictator";
          PartOf = [ "graphical-session.target" ];
          After = [ "graphical-session.target" ];
        };
        Service = {
          ExecStart = "${lib.getExe' cfg.capture.package "dictator-capture"} serve --log-level ${lib.escapeShellArg cfg.capture.logLevel}";
          Restart = "on-failure";
          RestartSec = 2;
          UMask = "0077";
          # Only the service itself hears SIGTERM: it still needs its audio
          # processes while it finishes the movie.
          KillMode = "mixed";
          TimeoutStopSec = 60;
          Environment = lib.mapAttrsToList (name: value: "${name}=${value}") (
            {
              XDG_CONFIG_HOME = configRoot;
              XDG_DATA_HOME = dataRoot;
              XDG_STATE_HOME = stateRoot;
            }
            // captureConfig
            // cfg.environment
            // {
              PATH = capturePath;
            }
          );
          EnvironmentFile = lib.optional (cfg.capture.environmentFile != null) cfg.capture.environmentFile;
        };
        Install = {
          WantedBy = [ "graphical-session.target" ];
        };
      };
    })
  ];
}
