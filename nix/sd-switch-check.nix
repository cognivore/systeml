# Exercise `sd-switch` on symlinked unit directories, matching what Home Manager
# builds under `$gen/home-files/.config/systemd/user`.
{
  pkgs,
  systeml,
}:
let
  sdSwitch = pkgs.callPackage ./sd-switch-shim.nix { inherit systeml; };
in
pkgs.runCommand "systeml-sd-switch-shim-check" { } ''
  set -euo pipefail
  work="$(mktemp -d)"
  trap 'rm -rf "$work"' EXIT

  mkdir -p "$work/store" "$work/old/default.target.wants" "$work/new/default.target.wants"

  cat > "$work/store/unchanged.service" <<'EOF'
  [Unit]
  Description=unchanged
  [Service]
  ExecStart=/bin/true
  EOF

  cat > "$work/store/changed-v1.service" <<'EOF'
  [Unit]
  Description=changed
  [Service]
  ExecStart=/bin/true v1
  EOF

  cat > "$work/store/changed-v2.service" <<'EOF'
  [Unit]
  Description=changed
  [Service]
  ExecStart=/bin/true v2
  EOF

  cat > "$work/store/keep-old-v1.service" <<'EOF'
  [Unit]
  Description=keep-old
  X-SwitchMethod=keep-old
  [Service]
  ExecStart=/bin/true v1
  EOF

  cat > "$work/store/keep-old-v2.service" <<'EOF'
  [Unit]
  Description=keep-old
  X-SwitchMethod=keep-old
  [Service]
  ExecStart=/bin/true v2
  EOF

  cat > "$work/store/added.service" <<'EOF'
  [Unit]
  Description=added
  [Service]
  ExecStart=/bin/true
  EOF

  cat > "$work/store/removed.service" <<'EOF'
  [Unit]
  Description=removed
  [Service]
  ExecStart=/bin/true
  EOF

  ln -s "$work/store/unchanged.service" "$work/old/unchanged.service"
  ln -s "$work/store/unchanged.service" "$work/new/unchanged.service"
  ln -s "$work/store/changed-v1.service" "$work/old/changed.service"
  ln -s "$work/store/changed-v2.service" "$work/new/changed.service"
  ln -s "$work/store/keep-old-v1.service" "$work/old/keep-old.service"
  ln -s "$work/store/keep-old-v2.service" "$work/new/keep-old.service"
  ln -s "$work/store/removed.service" "$work/old/removed.service"
  ln -s "$work/store/added.service" "$work/new/added.service"
  ln -s "$work/store/added.service" "$work/new/default.target.wants/added.service"

  # In an emptied environment: this build has gawk and more on its PATH, and
  # Home Manager's activation has not. The shim must carry what it runs.
  status=0
  log="$(env -i "${sdSwitch}/bin/sd-switch" --dry-run --verbose --old-units "$work/old" --new-units "$work/new" 2>&1)" || status=$?
  printf '%s\n' "$log"
  if [[ $status -ne 0 ]]; then
    echo "sd-switch ended with status $status in an emptied environment" >&2
    exit 1
  fi

  assert_has() {
    if ! printf '%s\n' "$log" | grep -Fq -- "$1"; then
      echo "MISSING expected line: $1" >&2
      exit 1
    fi
  }
  assert_lacks() {
    if printf '%s\n' "$log" | grep -Fq -- "$1"; then
      echo "UNEXPECTED line: $1" >&2
      exit 1
    fi
  }

  assert_has "would run: systemlctl daemon-reload"
  assert_has "would run: systemlctl --user restart changed.service"
  assert_has "keeping old: keep-old.service (X-SwitchMethod=keep-old)"
  assert_has "would run: systemlctl --user enable added.service"
  assert_has "would run: systemlctl --user start added.service"
  assert_has "would run: systemlctl --user stop removed.service"
  assert_has "would run: systemlctl --user disable removed.service"
  assert_has "unchanged: unchanged.service"
  assert_lacks "restart unchanged.service"
  assert_lacks "restart keep-old.service"

  touch "$out"
''
