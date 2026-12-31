# The home-manager module evaluated in a real home-manager configuration.
#
# SystemL takes over from systemd, so home-manager's "systemd supports only
# Linux" must not fail a Darwin configuration. Every other module's assertions
# must keep failing it.
#
# On Darwin the step that switches the units is also run, as generated, inside
# an activation shaped like Home Manager's: units that could not be switched
# must end the activation with an error that names them, after every later
# step has run.
{
  lib,
  pkgs,
  runCommand,
  home-manager,
  module,
}:
let
  inherit (pkgs.stdenv.hostPlatform) isDarwin;

  evaluate =
    extra:
    (home-manager.lib.homeManagerConfiguration {
      inherit pkgs;
      modules = [
        module
        extra
        {
          home = {
            username = "someone";
            homeDirectory = "/home/someone";
            stateVersion = "25.11";
          };
          systemd.user.services.probe.Service.ExecStart = "/bin/echo probe";
        }
      ];
    });
  builds = home: (builtins.tryEval home.activationPackage.drvPath).success;

  # home-manager throws on any access to a configuration with a failed
  # assertion, so the cause is shown by two configurations that differ only in
  # whether the other module's assertion holds.
  withRequirement =
    assertion:
    evaluate {
      assertions = [
        {
          inherit assertion;
          message =
            if assertion then throw "the message of an assertion that holds was read" else "a requirement";
        }
      ];
    };

  activation = home: home.config.home.activation.reloadSystemd.data;
  signed = activation (evaluate {
    systeml.signingIdentity = "An Identity";
  });

  # A SystemL whose `systemlctl` writes down what it is asked and refuses units
  # named `broken…`, and the activation step the module generates over it.
  fakeSysteml = pkgs.writers.writeRustBin "systemlctl" { } (builtins.readFile ./fake-systemlctl.rs);
  generated = activation (evaluate {
    systeml.package = fakeSysteml;
  });
  heading = "# 5. Diff old vs new units and apply via sd-switch.";
  cut = lib.splitString heading generated;
  switchUnits = heading + lib.last cut;
  # The same step over a shim that ends with an error and says nothing, as one
  # that was killed or broke before its account would.
  shim = lib.getExe (pkgs.callPackage ./sd-switch-shim.nix { systeml = fakeSysteml; });
  switchUnitsOverSilentShim =
    builtins.replaceStrings [ shim ] [ "${pkgs.coreutils}/bin/false" ]
      switchUnits;

  # An activation shaped as Home Manager generates it, read off a real
  # `activate`: strict mode, its helpers, an exit action of its own set before
  # the steps, the steps one after another in the same shell, and commands of
  # its own after the last step.
  activate =
    step:
    pkgs.writeText "activate" ''
      set -eu
      set -o pipefail
      source ${home-manager}/lib/bash/home-manager.sh
      VERBOSE_ARG=
      trap 'echo "the exit action of Home Manager, status $?" >> "$marks"' EXIT

      ${step}

      echo "a later step" >> "$marks"
      (exit "$laterStatus")
      echo "the last commands of Home Manager" >> "$marks"
      echo "the last commands of Home Manager" >&2
    '';

  behaviour = ''
    set -euo pipefail
    work="$(mktemp -d)"
    trap 'rm -rf "$work"' EXIT
    units=home-files/.config/systemd/user
    mkdir -p "$work/store" "$work/old/$units" "$work/new/$units"

    # unit FILE VERSION: a unit file as the store holds it.
    unit() { printf '[Unit]\nDescription=%s\n[Service]\nExecStart=/bin/true %s\n' "$1" "$2" > "$work/store/$1"; }
    # in_generation old|new NAME FILE: Home Manager links units, it does not copy them.
    in_generation() { ln -s "$work/store/$3" "$work/$1/$units/$2"; }

    fail() {
      echo "FAILED: $1" >&2
      exit 1
    }
    has() { grep -Fq -- "$2" "$1" || fail "$1 lacks: $2"; }
    lacks() { ! grep -Fq -- "$2" "$1" || fail "$1 holds: $2"; }
    # last_of FILE TEXT: the number of the last line holding this text.
    last_of() { grep -n -F -- "$2" "$1" | tail -n 1 | cut -d: -f1 || true; }
    # same_lines FILE LINE…: the file holds exactly these lines, in this order.
    same_lines() {
      local file="$1"
      shift
      diff -u <(printf '%s\n' "$@") "$file" || fail "$file does not hold exactly the lines expected"
    }

    # activation SCRIPT WANTED_STATUS [STATUS_OF_A_LATER_STEP]: run it where
    # nothing is inherited, with the two generations Home Manager would name.
    activation() {
      : > "$work/marks"
      rm -f "$work/calls"
      status=0
      env -i oldGenPath="$work/old" newGenPath="$work/new" marks="$work/marks" laterStatus="''${3:-0}" \
        FAKE_SYSTEMLCTL_CALLS="$work/calls" \
        ${pkgs.runtimeShell} "$1" > "$work/out" 2> "$work/err" || status=$?
      cat "$work/out" "$work/err"
      [[ $status -eq $2 ]] || fail "the activation ended with status $status where $2 was expected"
    }

    unit changed-v1.service v1
    unit changed-v2.service v2
    in_generation old changed.service changed-v1.service
    in_generation new changed.service changed-v2.service

    # 1. Every unit is switched: the activation is as it would be without SystemL's step.
    activation ${activate switchUnits} 0
    has "$work/calls" "--user restart changed.service"
    same_lines "$work/marks" \
      "a later step" \
      "the last commands of Home Manager" \
      "the exit action of Home Manager, status 0"
    lacks "$work/err" "systeml:"

    # 2. The same, and a later step fails: its status is the activation's.
    activation ${activate switchUnits} 7 7
    same_lines "$work/marks" \
      "a later step" \
      "the exit action of Home Manager, status 7"
    lacks "$work/err" "systeml:"

    # 3. One unit is refused: every later step and Home Manager's own last
    #    commands and exit action still run, then the activation ends with an
    #    error whose last words name the unit and say what that means.
    unit broken-v1.service v1
    unit broken-v2.service v2
    in_generation old broken.service broken-v1.service
    in_generation new broken.service broken-v2.service

    activation ${activate switchUnits} 1
    has "$work/calls" "--user restart changed.service"
    has "$work/calls" "--user restart broken.service"
    same_lines "$work/marks" \
      "a later step" \
      "the last commands of Home Manager" \
      "the exit action of Home Manager, status 0"
    has "$work/err" "systeml: the units were not all switched."
    has "$work/err" "systeml: Home Manager installed this generation, but SystemL did not bring every unit onto it."
    has "$work/err" "1 action failed:"
    has "$work/err" "  systemlctl --user restart broken.service (exit status 5)"
    has "$work/err" "The unit files on disk are now newer than what runs"
    lacks "$work/err" "restart changed.service (exit status"
    last="$(last_of "$work/err" "the last commands of Home Manager")"
    named="$(last_of "$work/err" "systemlctl --user restart broken.service (exit status 5)")"
    [[ -n "$last" && -n "$named" && "$last" -lt "$named" ]] \
      || fail "the failed unit is not named after Home Manager's last commands"

    # 4. The same, and a later step fails too: its status is kept, and the
    #    units left behind are still named.
    activation ${activate switchUnits} 7 7
    same_lines "$work/marks" \
      "a later step" \
      "the exit action of Home Manager, status 7"
    has "$work/err" "  systemlctl --user restart broken.service (exit status 5)"

    # 5. The shim ends with an error and no account: the activation says that
    #    it does not know which units were left behind, and ends with an error.
    activation ${activate switchUnitsOverSilentShim} 1
    same_lines "$work/marks" \
      "a later step" \
      "the last commands of Home Manager" \
      "the exit action of Home Manager, status 0"
    has "$work/err" "systeml: sd-switch ended with status 1 before it could say which unit actions failed"
    has "$work/err" "the unit files on disk may be newer than what runs"
  '';
in
assert lib.assertMsg (
  isDarwin
  ->
    lib.hasInfix "--sign 'An Identity'" signed && !lib.hasInfix "codesign" (activation (evaluate { }))
) "the binary is not signed exactly when an identity is set";
assert lib.assertMsg (builds (withRequirement true)) "a valid configuration does not build";
assert lib.assertMsg (
  !builds (withRequirement false)
) "another module's failing assertion does not stop the build";
assert lib.assertMsg (
  isDarwin -> builtins.length cut == 2
) "the activation no longer has exactly one step headed: ${heading}";
assert lib.assertMsg (
  isDarwin -> switchUnitsOverSilentShim != switchUnits
) "the step that switches the units no longer runs the shim this check builds";
runCommand "systeml-home-manager-module-check" { } (
  lib.optionalString isDarwin behaviour
  + ''
    touch $out
  ''
)
