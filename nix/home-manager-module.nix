{
  config,
  lib,
  pkgs,
  ...
}:

let
  inherit (lib)
    mkIf
    mkOption
    mkForce
    types
    ;

  isDarwin = pkgs.stdenv.hostPlatform.isDarwin;

  cfg = config.systeml;

  # The configHome path that home-manager's systemd.nix uses to lay out
  # generated units inside the home-files tree. We mirror the exact same
  # location so `home.activation.reloadSystemd` (when we override it) sees
  # the same `$newGenPath/home-files/.config/systemd/user` directory.
  configHome = lib.removePrefix config.home.homeDirectory config.xdg.configHome;
  unitsSubdir = "${configHome}/systemd/user";

  # The on-disk plist label and path. Kept in sync with the activation
  # script below; both must agree or bootout/bootstrap will leave stale
  # entries in launchd.
  plistLabel = "com.memorici.systeml";
  plistPath = "${config.home.homeDirectory}/Library/LaunchAgents/${plistLabel}.plist";
  logDir = "${config.home.homeDirectory}/Library/Logs";

  # Stable on-disk path for the systeml binary itself. The activation
  # script copies (not symlinks) ${cfg.package}/bin/systeml here every
  # switch.
  #
  # Why bother: macOS TCC keys grants by binary path + content. If the
  # plist points directly at /nix/store/<hash>/bin/systeml, every nix
  # update of systeml rotates <hash> and macOS treats the daemon as a
  # brand-new binary that's never been granted Full Disk Access /
  # Accessibility / etc. — re-prompting (or silently denying for
  # launchd-spawned processes that get no UI prompt). With a stable
  # location under ~/.local/state, the user grants TCC once and the
  # grant survives systeml upgrades.
  stableSystemlBin = "${config.home.homeDirectory}/.local/state/systeml/bin/systeml";
  stableSystemlDir = "${config.home.homeDirectory}/.local/state/systeml/bin";

  # Render the LaunchAgent plist for the systeml daemon itself.
  #
  # ProgramArguments[0] is the stable binary path, *not* /bin/sh wrapping
  # wait4path. We don't need wait4path because our binary lives under
  # the user's home, which is mounted by the time any LaunchAgent runs
  # at login. Side benefit: macOS Login Items / Background Items shows
  # the agent as "systeml" rather than "sh".
  daemonPlist = pkgs.writeText "${plistLabel}.plist" (
    lib.generators.toPlist { escape = true; } {
      Label = plistLabel;
      ProgramArguments = [
        stableSystemlBin
        "--foreground"
        "--log-level"
        cfg.logLevel
      ];
      KeepAlive = true;
      RunAtLoad = true;
      ProcessType = "Interactive";
      EnvironmentVariables = {
        PATH = "/usr/bin:/bin:/usr/sbin:/sbin";
      };
      StandardOutPath = "${logDir}/systeml.out.log";
      StandardErrorPath = "${logDir}/systeml.err.log";
    }
  );

  installUnsigned = ''
    if ! cmp -s ${cfg.package}/bin/systeml ${lib.escapeShellArg stableSystemlBin}; then
      verboseEcho "Refreshing stable systeml binary at ${stableSystemlBin}"
      run install -Dm755 -T ${cfg.package}/bin/systeml ${lib.escapeShellArg stableSystemlBin}
      run rm -f ${lib.escapeShellArg signedFrom}
      systemlBinChanged=1
    fi
  '';

  # A signed copy never equals the store's, so a note says what it was made
  # from. It is signed before it replaces the installed one.
  signedFrom = "${stableSystemlDir}/.signed-from";
  installSigned = ''
    systemlSource=${lib.escapeShellArg "${cfg.package} ${cfg.signingIdentity}"}
    if [[ ! -e ${lib.escapeShellArg stableSystemlBin} || "$(cat ${lib.escapeShellArg signedFrom} 2>/dev/null)" != "$systemlSource" ]]; then
      verboseEcho "Signing a new systeml binary for ${stableSystemlBin}"
      systemlStaged=${lib.escapeShellArg "${stableSystemlBin}.new"}
      run install -Dm755 -T ${cfg.package}/bin/systeml "$systemlStaged"
      if run /usr/bin/codesign --force --identifier ${plistLabel} \
          --sign ${lib.escapeShellArg cfg.signingIdentity} "$systemlStaged"; then
        run mv -f "$systemlStaged" ${lib.escapeShellArg stableSystemlBin}
        [[ -v DRY_RUN ]] || printf '%s\n' "$systemlSource" > ${lib.escapeShellArg signedFrom}
        systemlBinChanged=1
      elif [[ -e ${lib.escapeShellArg stableSystemlBin} ]]; then
        run rm -f "$systemlStaged"
        warnEcho "systeml: signing failed (above), so the installed version stays. Unlock the login keychain and switch again."
      else
        run mv -f "$systemlStaged" ${lib.escapeShellArg stableSystemlBin}
        systemlBinChanged=1
        warnEcho "systeml: signing failed (above), so it was installed unsigned. Unlock the login keychain and switch again."
      fi
    fi
  '';

  # The sd-switch replacement that targets `systemlctl`.
  sdSwitchShim = pkgs.callPackage ./sd-switch-shim.nix { systeml = cfg.package; };

in
{
  # ---------------------------------------------------------------------------
  # Options
  # ---------------------------------------------------------------------------
  options.systeml = {
    enable = mkOption {
      type = types.bool;
      default = isDarwin;
      defaultText = lib.literalExpression "pkgs.stdenv.hostPlatform.isDarwin";
      description = ''
        Whether to enable the SystemL home-manager compat overlay. When
        enabled on Darwin, this makes `systemd.user.services.*` and friends
        work by routing them through the SystemL user-mode daemon instead
        of the (non-existent) Linux systemd. On Linux this is a no-op and
        upstream `modules/systemd.nix` continues to handle activation.
      '';
    };

    package = mkOption {
      type = types.package;
      default = pkgs.systeml or (pkgs.callPackage ./package.nix { });
      defaultText = lib.literalExpression "pkgs.systeml";
      description = ''
        The SystemL package providing the `systeml` daemon and `systemlctl`
        CLI binaries. Override this to point at a local checkout or a
        different revision.
      '';
    };

    systemctlAlias = mkOption {
      type = types.bool;
      default = false;
      description = ''
        Install a `systemctl` symlink alongside `systemlctl` (and a
        matching `journalctl` is already provided by the systeml package).

        macOS has no native `systemctl`, so the name is free. Enable
        this if you want shell scripts and muscle memory that type
        `systemctl --user start foo` to work without aliasing. The
        actual binary is the same as `systemlctl`; clap reads
        `argv[0]` only for the program-name in help text — all
        subcommands behave identically either way.
      '';
    };

    signingIdentity = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "Apple Development: you@example.com (TEAMID)";
      description = ''
        Code-signing identity for the installed `systeml` binary: a name or
        SHA-1 hash that `security find-identity -v -p codesigning` lists.

        macOS charges what a service does to SystemL, so permissions such as
        Full Disk Access and Bluetooth are granted to `systeml`. Without an
        identity macOS knows the binary by its hash alone, and every update
        loses them. With one, a permission granted once stays.

        If signing fails, say because the keychain is locked, the activation
        warns and keeps the installed binary.
      '';
    };

    logLevel = mkOption {
      type = types.str;
      default = "info";
      example = "debug";
      description = ''
        Log level passed to the `systeml` daemon via `--log-level`. Mirrors
        the standard tracing levels: `error`, `warn`, `info`, `debug`,
        `trace`.
      '';
    };
  };

  # home-manager's systemd module asserts `lib.platforms.linux` as soon as
  # `systemd.user.enable` is on. SystemL supplies the activation logic that
  # assertion stands for, so exactly that one is dropped; every other module's
  # assertions stay. Should home-manager reword it, evaluation fails with its
  # message instead of passing silently.
  options.assertions = mkOption {
    apply =
      let
        linuxOnly = (lib.hm.assertions.assertPlatform "systemd" pkgs lib.platforms.linux).message;
      in
      if isDarwin && cfg.enable then lib.filter (a: a.assertion || a.message != linuxOnly) else lib.id;
  };

  # ---------------------------------------------------------------------------
  # Config
  # ---------------------------------------------------------------------------
  #
  # Everything below is gated on (isDarwin && cfg.enable). On Linux the
  # module evaluates to an empty config, leaving upstream systemd.nix
  # untouched — that is the contract the README promises.
  config = mkIf (isDarwin && cfg.enable) {
    # The daemon itself, plus the CLI, on the user's PATH.
    home.packages = [
      cfg.package
    ]
    # Optional `systemctl` symlink. Lives in its own tiny derivation
    # so it can be added/removed independently of cfg.package without
    # forcing a rebuild of the systeml binaries themselves.
    ++ lib.optional cfg.systemctlAlias (
      pkgs.runCommand "systemctl-alias-for-systemlctl" { } ''
        mkdir -p $out/bin
        ln -s ${cfg.package}/bin/systemlctl $out/bin/systemctl
      ''
    );

    # Force-enable upstream's systemd.user knob. By default it is gated on
    # `pkgs.stdenv.isLinux`, which means every option underneath it would
    # otherwise be inert on Darwin. mkForce wins over the upstream default.
    systemd.user.enable = mkForce true;

    # Replace upstream's `home.activation.reloadSystemd` (defined in
    # home-manager/modules/systemd.nix, lines 495–554). We keep the same
    # DAG entry name so any module that ordered itself relative to
    # `reloadSystemd` continues to work.
    home.activation.reloadSystemd = mkForce (
      lib.hm.dag.entryAfter [ "linkGeneration" ] ''
        # Disable errexit so a single failing unit doesn't abort the rest
        # of the activation script.
        set +e

        # 1. Ensure XDG_RUNTIME_DIR. macOS has no convention for this, so
        #    we synthesise one under the user's temporary directory, as the
        #    daemon does: launchd gives it that one as $TMPDIR, which in a
        #    Nix shell or over SSH names another. The daemon and systemlctl
        #    both honour $XDG_RUNTIME_DIR for the bus socket location.
        if [[ -z "''${XDG_RUNTIME_DIR:-}" ]]; then
          export XDG_RUNTIME_DIR="$(/usr/bin/getconf DARWIN_USER_TEMP_DIR)systeml-$(id -u)"
        fi
        if [[ ! -d "$XDG_RUNTIME_DIR" ]]; then
          run mkdir -p "$XDG_RUNTIME_DIR"
          run chmod 0700 "$XDG_RUNTIME_DIR"
        fi

        # 1a. Ensure the stable-systeml-binary directory exists, and
        #     refresh the on-disk copy of the systeml binary if it has
        #     drifted from the nix-store source. install -Dm755 -T does
        #     an atomic copy. Skipping when content matches keeps mtime
        #     stable, which some macOS TCC heuristics care about.
        #
        #     If we *did* copy, also `launchctl kickstart -k` so the
        #     running daemon picks up the new image — launchd holds the
        #     old binary's text mapping until the process exits, so a
        #     plain file-replacement doesn't take effect by itself.
        run mkdir -p ${lib.escapeShellArg stableSystemlDir}
        systemlBinChanged=0
        ${if cfg.signingIdentity == null then installUnsigned else installSigned}

        # 2. Ensure ~/Library/Logs and ~/Library/LaunchAgents exist.
        run mkdir -p ${lib.escapeShellArg logDir}
        run mkdir -p ${lib.escapeShellArg "${config.home.homeDirectory}/Library/LaunchAgents"}

        # 3. Install / refresh the systeml LaunchAgent. We follow the
        #    bootout-then-bootstrap pattern from
        #    home-manager/modules/launchd/default.nix so that an updated
        #    plist actually takes effect (launchd caches plists in memory).
        srcPlist=${daemonPlist}
        dstPlist=${lib.escapeShellArg plistPath}
        domain="gui/$UID"
        agentName=${lib.escapeShellArg plistLabel}

        if ! cmp -s "$srcPlist" "$dstPlist"; then
          if [[ -f "$dstPlist" ]]; then
            verboseEcho "Bootstrapping out previous systeml agent"
            bootout_output=$(/bin/launchctl bootout "$domain/$agentName" 2>&1) || {
              if [[ "$bootout_output" != *"No such process"* ]]; then
                warnEcho "launchctl bootout failed: $bootout_output"
              fi
            }
            sleep 1
          fi
          verboseEcho "Installing systeml agent plist to $dstPlist"
          run install -Dm444 -T "$srcPlist" "$dstPlist"
          bootstrap_output=$(/bin/launchctl bootstrap "$domain" "$dstPlist" 2>&1) || {
            warnEcho "launchctl bootstrap failed: $bootstrap_output"
          }
        else
          verboseEcho "systeml agent plist already up to date"
          # Even if the plist is unchanged, make sure it's loaded.
          /bin/launchctl print "$domain/$agentName" >/dev/null 2>&1 \
            || /bin/launchctl bootstrap "$domain" "$dstPlist" >/dev/null 2>&1 \
            || true

          # If we replaced the systeml binary at the stable path but the
          # plist itself didn't change, launchd is still running the old
          # binary's text mapping. Kickstart -k to give it the fresh image.
          if [[ "$systemlBinChanged" == "1" ]]; then
            verboseEcho "kickstarting systeml agent to pick up refreshed binary"
            /bin/launchctl kickstart -k "$domain/$agentName" >/dev/null 2>&1 || true
          fi
        fi

        # 4. Wait for the daemon's bus socket to appear, then run
        #    daemon-reload. macOS checks a new binary before its first
        #    start, which took 7 s once. If the daemon never came up (e.g.
        #    crashing on a config error), we fall through to sd-switch
        #    which will surface its own errors.
        for _ in {1..75}; do
          if ${cfg.package}/bin/systemlctl --user is-system-running >/dev/null 2>&1; then
            break
          fi
          sleep 0.2
        done

        # 5. Diff old vs new units and apply via sd-switch.
        if [[ -v oldGenPath ]]; then
          oldUnitsDir="$oldGenPath/home-files${unitsSubdir}"
          if [[ ! -e "$oldUnitsDir" ]]; then
            oldUnitsDir=
          fi
        else
          oldUnitsDir=
        fi

        newUnitsDir="$newGenPath/home-files${unitsSubdir}"
        if [[ ! -e "$newUnitsDir" ]]; then
          newUnitsDir=${pkgs.emptyDirectory}
        fi

        # Its standard output is its account of the actions that failed,
        # empty when none did. What it says as it goes is on standard error.
        systemlSwitchStatus=0
        systemlSwitchAccount="$(
          ${lib.getExe sdSwitchShim} \
            ''${DRY_RUN:+--dry-run} ''${VERBOSE_ARG:-} \
            ''${oldUnitsDir:+--old-units "$oldUnitsDir"} \
            --new-units "$newUnitsDir"
        )" || systemlSwitchStatus=$?

        unset newUnitsDir oldUnitsDir

        # 6. Units that were not brought onto this generation must not pass
        #    for a finished switch. The steps after this one still run: the
        #    generation is installed by now whatever SystemL did, and its
        #    links and launch agents belong to it. So the failure is said
        #    here, and said again as the last words of the activation, which
        #    then ends with an error.
        if (( systemlSwitchStatus != 0 )); then
          systemlSwitchFailure() {
            if [[ -n "$systemlSwitchAccount" ]]; then
              errorEcho "systeml: Home Manager installed this generation, but SystemL did not bring every unit onto it."
              errorEcho "$systemlSwitchAccount"
              errorEcho "systeml: The unit files on disk are now newer than what runs: each unit named above still runs what was started before this switch, or does not run. SystemL's log says why: ${logDir}/systeml.err.log. A later switch acts on a unit only when its file changes again, so run each command above by hand once the cause is repaired."
            else
              errorEcho "systeml: sd-switch ended with status $systemlSwitchStatus before it could say which unit actions failed, so which units are on this generation is not known. Home Manager installed the generation: the unit files on disk may be newer than what runs. What sd-switch said is above, under \"Activating reloadSystemd\". Compare \`systemlctl --user list-units\` with the units this switch changed, and restart those left behind."
            fi
          } >&2
          errorEcho "systeml: the units were not all switched. The rest of the activation goes on; this is reported again when it ends, and it ends with an error." >&2

          # Home Manager has an exit action of its own (it removes a
          # temporary GC root). It still runs, first, and sees the status
          # it would have seen.
          eval "systemlEarlierExit=( $(trap -p EXIT) )"
          systemlLeave() {
            set +e
            (exit "$1")
            eval "''${systemlEarlierExit[2]:-}"
            systemlSwitchFailure
            if (( $1 == 0 )); then exit 1; fi
            exit "$1"
          }
          trap 'systemlLeave $?' EXIT
        fi
        set -e
      ''
    );
  };
}
