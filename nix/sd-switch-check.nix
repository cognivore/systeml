# Exercise `sd-switch` on symlinked unit directories, matching what Home Manager
# builds under `$gen/home-files/.config/systemd/user`.
#
# A dry run of the shim as it is installed says what it would do. Live runs of
# the same script over a `systemlctl` that writes down what it is asked, and
# refuses units named `broken…` (fake-systemlctl.rs), show what it does and
# what it answers when an action fails. Every run is in an emptied
# environment: this build has gawk and more on its PATH, and Home Manager's
# activation has not, so the shim must carry what it runs.
{
  pkgs,
  systeml,
}:
let
  sdSwitch = pkgs.callPackage ./sd-switch-shim.nix { inherit systeml; };
  fakeSysteml = pkgs.writers.writeRustBin "systemlctl" { } (builtins.readFile ./fake-systemlctl.rs);
  sdSwitchOverFake = pkgs.callPackage ./sd-switch-shim.nix { systeml = fakeSysteml; };
in
pkgs.runCommand "systeml-sd-switch-shim-check" { } ''
  set -euo pipefail
  work="$(mktemp -d)"
  trap 'rm -rf "$work"' EXIT

  # unit FILE VERSION [METHOD]: a unit file as the store holds it.
  unit() {
    {
      echo "[Unit]"
      echo "Description=$1"
      if [[ -n "''${3:-}" ]]; then echo "X-SwitchMethod=$3"; fi
      echo "[Service]"
      echo "ExecStart=/bin/true $2"
    } > "$work/store/$1"
  }
  # in_generation old|new NAME FILE: Home Manager links units, it does not copy them.
  in_generation() { ln -s "$work/store/$3" "$work/$1/$2"; }

  mkdir -p "$work/store" "$work/old/default.target.wants" "$work/new/default.target.wants"

  unit unchanged.service v1
  unit changed-v1.service v1
  unit changed-v2.service v2
  unit keep-old-v1.service v1 keep-old
  unit keep-old-v2.service v2 keep-old
  unit reloaded-v1.service v1 reload
  unit reloaded-v2.service v2 reload
  unit cycled-v1.service v1 stop-start
  unit cycled-v2.service v2 stop-start
  unit added.service v1
  unit removed.service v1

  in_generation old unchanged.service unchanged.service
  in_generation new unchanged.service unchanged.service
  in_generation old changed.service changed-v1.service
  in_generation new changed.service changed-v2.service
  in_generation old keep-old.service keep-old-v1.service
  in_generation new keep-old.service keep-old-v2.service
  in_generation old reloaded.service reloaded-v1.service
  in_generation new reloaded.service reloaded-v2.service
  in_generation old cycled.service cycled-v1.service
  in_generation new cycled.service cycled-v2.service
  in_generation old removed.service removed.service
  in_generation new added.service added.service
  ln -s "$work/store/added.service" "$work/new/default.target.wants/added.service"

  fail() {
    echo "FAILED: $1" >&2
    exit 1
  }
  # has FILE LINE: the file holds this text.
  has() { grep -Fq -- "$2" "$1" || fail "$1 lacks: $2"; }
  # lacks FILE TEXT: the file holds this text nowhere.
  lacks() { ! grep -Fq -- "$2" "$1" || fail "$1 holds: $2"; }
  # same_lines FILE LINE…: the file holds exactly these lines, in any order.
  same_lines() {
    local file="$1"
    shift
    diff -u <(printf '%s\n' "$@" | sort) <(sort "$file") || fail "$file does not hold exactly the lines expected"
  }
  # before FILE EARLIER LATER: both lines are there, in this order.
  before() {
    local earlier later
    earlier="$(grep -n -Fx -- "$2" "$1" | head -n 1 | cut -d: -f1 || true)"
    later="$(grep -n -Fx -- "$3" "$1" | head -n 1 | cut -d: -f1 || true)"
    [[ -n "$earlier" && -n "$later" && "$earlier" -lt "$later" ]] || fail "$1 does not hold '$2' before '$3'"
  }

  # ---------------------------------------------------------------------------
  # 1. A dry run of the installed shim.
  # ---------------------------------------------------------------------------
  status=0
  env -i "${sdSwitch}/bin/sd-switch" --dry-run --verbose --old-units "$work/old" --new-units "$work/new" \
    > "$work/account" 2> "$work/log" || status=$?
  cat "$work/log"
  [[ $status -eq 0 ]] || fail "the dry run ended with status $status in an emptied environment"
  [[ ! -s "$work/account" ]] || fail "a dry run that found nothing wrong wrote an account: $(cat "$work/account")"

  has "$work/log" "would run: systemlctl daemon-reload"
  has "$work/log" "would run: systemlctl --user restart changed.service"
  has "$work/log" "keeping old: keep-old.service (X-SwitchMethod=keep-old)"
  has "$work/log" "would run: systemlctl --user reload reloaded.service"
  has "$work/log" "would run: systemlctl --user stop cycled.service"
  has "$work/log" "would run: systemlctl --user start cycled.service"
  has "$work/log" "would run: systemlctl --user enable added.service"
  has "$work/log" "would run: systemlctl --user start added.service"
  has "$work/log" "would run: systemlctl --user stop removed.service"
  has "$work/log" "would run: systemlctl --user disable removed.service"
  has "$work/log" "unchanged: unchanged.service"
  lacks "$work/log" "restart unchanged.service"
  lacks "$work/log" "restart keep-old.service"

  # live WANTED_STATUS: the shim over the fake systemlctl, on the units as they are now.
  live() {
    rm -f "$work/calls"
    status=0
    env -i FAKE_SYSTEMLCTL_CALLS="$work/calls" \
      "${sdSwitchOverFake}/bin/sd-switch" --verbose --old-units "$work/old" --new-units "$work/new" \
      > "$work/account" 2> "$work/log" || status=$?
    cat "$work/log"
    [[ $status -eq $1 ]] || fail "sd-switch ended with status $status where $1 was expected"
  }
  healthy=(
    "--user is-system-running"
    "daemon-reload"
    "--user restart changed.service"
    "--user reload reloaded.service"
    "--user stop cycled.service"
    "--user start cycled.service"
    "--user enable added.service"
    "--user start added.service"
    "--user stop removed.service"
    "--user disable removed.service"
  )

  # ---------------------------------------------------------------------------
  # 2. Every action succeeds: each changed unit gets its method and nothing
  #    else is touched. A changed unit that says keep-old is not restarted,
  #    reloaded, stopped or started.
  # ---------------------------------------------------------------------------
  live 0
  same_lines "$work/calls" "''${healthy[@]}"
  lacks "$work/calls" "keep-old.service"
  lacks "$work/calls" "unchanged.service"
  [[ ! -s "$work/account" ]] || fail "a run without failures wrote an account: $(cat "$work/account")"
  # What systemlctl says on standard output is shown, and kept out of the account.
  has "$work/log" "fake systemlctl: --user restart changed.service"

  # ---------------------------------------------------------------------------
  # 3. One restart is refused: it is said at once, the other units are still
  #    tried, the account names it and the status is 1.
  # ---------------------------------------------------------------------------
  unit broken-v1.service v1
  unit broken-v2.service v2
  in_generation old broken.service broken-v1.service
  in_generation new broken.service broken-v2.service

  live 1
  same_lines "$work/calls" "''${healthy[@]}" "--user restart broken.service"
  # Removed units are handled after new and changed ones, so these came after the refusal.
  before "$work/calls" "--user restart broken.service" "--user stop removed.service"
  before "$work/calls" "--user restart broken.service" "--user disable removed.service"
  lacks "$work/calls" "keep-old.service"
  has "$work/log" "[sd-switch] failed: systemlctl --user restart broken.service (exit status 5)"
  same_lines "$work/account" \
    "1 action failed:" \
    "  systemlctl --user restart broken.service (exit status 5)"

  # ---------------------------------------------------------------------------
  # 4. A unit with a switch method nobody knows is left alone and counted,
  #    beside the refused restart. The other units are still tried.
  # ---------------------------------------------------------------------------
  unit typo-v1.service v1 stop_start
  unit typo-v2.service v2 stop_start
  in_generation old typo.service typo-v1.service
  in_generation new typo.service typo-v2.service

  live 1
  same_lines "$work/calls" "''${healthy[@]}" "--user restart broken.service"
  lacks "$work/calls" "typo.service"
  [[ "$(head -n 1 "$work/account")" == "2 actions failed:" ]] || fail "the account does not begin with the number of failed actions"
  same_lines "$work/account" \
    "2 actions failed:" \
    "  systemlctl --user restart broken.service (exit status 5)" \
    "  typo.service: unknown X-SwitchMethod 'stop_start', so nothing was done to it"

  touch "$out"
''
