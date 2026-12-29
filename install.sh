#!/bin/sh
# puts stevedore in ~/.local/bin, without sudo. run it again to update.
#   curl -fsSL https://github.com/semyonfox/stevedore/releases/latest/download/install.sh | sh
#   curl -fsSL https://github.com/semyonfox/stevedore/releases/latest/download/install.sh | sh -s -- --uninstall
# STEVEDORE_VERSION=v1.0.0 picks a release, otherwise it is the latest
set -eu

repo=https://github.com/semyonfox/stevedore
bin=$HOME/.local/bin/stevedore
# the checksum of what this script installed, so it never replaces or removes anything else
note=$HOME/.local/share/stevedore/installed.sha256
units=${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user
state=$HOME/.local/state/stevedore

fail() {
  echo "stevedore: $*" >&2
  exit 1
}

sum() {
  sha256sum "$1" | cut -d ' ' -f 1
}

check_ours() {
  if [ -e "$bin" ] || [ -L "$bin" ]; then
    # the second one is for an install that was cut short before the note
    if { [ ! -f "$note" ] || [ "$(sum "$bin")" != "$(cat "$note")" ]; } && [ "$(sum "$bin")" != "${1:-}" ]; then
      fail "$bin was not put there by this script, or was changed since. move it away first"
    fi
  fi
}

uninstall() {
  [ -e "$bin" ] || fail "there is no $bin"
  check_ours
  for s in "$state" "$HOME/.local/state/jobq" "${STEVEDORE_HOME:-$state}"; do
    [ -z "$(ls "$s/live" 2>/dev/null)" ] || fail "jobs are still running or waiting in $s. see stevedore status"
  done
  rm "$bin" "$note"
  rmdir "$(dirname "$note")" 2>/dev/null || true
  for unit in app-stevedore.slice app-stevedore-work.slice app-jobq.slice; do
    # only what the program wrote itself
    if grep -qsE '^Description=(Queued agent jobs|The queue itself, apart from the jobs|Copying to other machines)$' "$units/$unit"; then
      rm -f "$units/$unit"
    fi
  done
  systemctl --user daemon-reload || true
  echo "removed $bin and its systemd units. if an agent uses it as a hook, take that out of its settings"
  if [ -d "$state" ]; then echo "settings, results and work folders are still in $state"; fi
}

install() {
  [ "$(uname -s)" = Linux ] || fail "it needs Linux with systemd"
  case $(uname -m) in
    x86_64) name=stevedore-x86_64-linux ;;
    aarch64) name=stevedore-aarch64-linux ;;
    *) fail "there is no build for $(uname -m)" ;;
  esac
  [ -f /sys/fs/cgroup/cgroup.controllers ] || fail "it needs cgroup v2, which this machine doesn't use"
  systemctl --user show-environment >/dev/null 2>&1 || fail "it needs a systemd user session, and systemctl --user doesn't work here"
  version=$(systemctl --version | sed -n '1s/^systemd \([0-9]*\).*/\1/p')
  [ "${version:-0}" -ge 252 ] || fail "it needs systemd 252 or later, and this is ${version:-an unknown version}"

  from=$repo/releases/latest/download
  [ -z "${STEVEDORE_VERSION:-}" ] || from=$repo/releases/download/$STEVEDORE_VERSION
  mkdir -p "$(dirname "$bin")" "$(dirname "$note")"
  # not in /tmp, where some machines don't let programs start
  temp=$(mktemp -d "$(dirname "$note")/new.XXXXXX")
  trap 'rm -rf "$temp"' EXIT
  for file in "$name" SHA256SUMS; do
    curl -fsSL --proto-redir =https "${STEVEDORE_FROM:-$from}/$file" -o "$temp/$file" || fail "could not download $file"
  done
  want=$(sed -n "s/^\([0-9a-f]\{64\}\)  $name\$/\1/p" "$temp/SHA256SUMS")
  # an empty one never matches either
  [ "$(sum "$temp/$name")" = "$want" ] || fail "the checksum of $name is wrong, so nothing was installed"
  check_ours "$want"
  chmod 755 "$temp/$name"
  version=$("$temp/$name" --version) || fail "the program doesn't start here"

  # in one step, so a queue that is in use never sees half a file. jobs that run or wait carry on
  mv -fT "$temp/$name" "$bin"
  echo "$want" > "$note"
  echo "installed $version in $bin"
  case :$PATH: in *:"$HOME/.local/bin":*) ;; *) echo "add ~/.local/bin to your PATH to use it" ;; esac
  if [ "$(loginctl show-user "$(id -un)" -p Linger --value 2>/dev/null)" != yes ]; then
    echo "if other machines will send jobs here, run: loginctl enable-linger"
  fi
  echo "try: stevedore run -- echo hello"
}

# all of it is read before any of it runs
case ${1:-} in
  '') install ;;
  --uninstall) uninstall ;;
  *) fail "the only option is --uninstall" ;;
esac
