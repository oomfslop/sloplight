#!/usr/bin/env bash
# Installs a new DEB and removes it, then upgrades to it from an older one. Only for disposable machines without a desktop.
# Usage: sudo test_deb_upgrade.sh OLD NEW DESKTOP_USER
set -uo pipefail
old=$(realpath "$1") new=$(realpath "$2") user=$3
work=$(mktemp -d)
failures=0

check() {
  local name=$1 output
  shift
  if output=$("$@" 2>&1); then
    echo "PASS  $name"
    return 0
  fi
  echo "FAIL  $name"
  head -n 30 <<<"$output" | sed 's/^/      /'
  failures=$((failures + 1))
  return 1
}

step() {
  local name=$1
  shift
  printf '\n== %s\n' "$name"
  if ! "$@" >"$work/log" 2>&1; then
    tail -n 80 "$work/log"
    echo "FAIL  $name"
    exit 1
  fi
  grep -iE '^(warning|error|==>)' "$work/log" | sed 's/^/      /'
}

list_files() {
  dpkg-deb --fsys-tarfile "$1" | tar -t | sed -n 's#^\./\(.*[^/]\)$#/\1#p' | sort
}

is_equal() { [[ "$1" == "$2" ]] || { echo "$1, expected $2"; return 1; }; }
is_empty() { [[ -z "$1" ]] || { echo "$1"; return 1; }; }
is_verified() { is_empty "$(dpkg --verify vibeshine)"; }
are_absent() {
  local path found=0
  while read -r path; do
    [[ ! -e "$path" && ! -L "$path" ]] || { echo "$path"; found=1; }
  done <"$1"
  return $found
}

check_installation() {
  local package=$1 version helpers=/usr/libexec/vibeshine unit
  version=$(dpkg-deb -f "$package" Version)
  check "version $version is installed" is_equal "$(dpkg-query -W -f '${Status} ${Version}' vibeshine)" "install ok installed $version"
  check 'the files are those of the package' is_verified
  check 'the program starts' runuser -u "$user" -- /usr/bin/vibeshine --version
  check 'the public program has no capabilities' is_empty "$(getcap "$(realpath /usr/bin/vibeshine)")"
  check 'owner and mode of the host' is_equal "$(stat -c '%U:%G %a' $helpers/vibeshine-host)" 'root:vibeshine 750'
  check 'capabilities of the host' is_equal "$(getcap $helpers/vibeshine-host)" "$helpers/vibeshine-host cap_sys_admin,cap_sys_nice=p"
  check 'owner and mode of the broker' is_equal "$(stat -c '%U:%G %a' $helpers/vibeshine-session-broker)" 'root:root 700'
  check 'capabilities of the broker' is_equal "$(getcap $helpers/vibeshine-session-broker)" \
    "$helpers/vibeshine-session-broker cap_kill,cap_setgid,cap_setuid=p"
  for unit in $(dpkg -L vibeshine | grep '^/usr/lib/systemd/system/'); do
    check "systemd accepts ${unit##*/}" systemd-analyze verify --man=no --recursive-errors=no "$unit"
  done
}

check_service() {
  check 'the controller starts with the system' systemctl is-enabled vibeshine-session-controller.service
  sleep 5
  check 'the controller runs' systemctl is-active vibeshine-session-controller.service ||
    journalctl --no-pager -n 30 -u vibeshine-session-controller.service
}

configure() {
  step "configure it for $user" /usr/bin/vibeshine configure "$user"
  step 'start the controller' systemctl enable --now vibeshine-session-controller.service
  check_service
}

if [[ $(dpkg-query -W -f '${db:Status-Status}' vibeshine 2>/dev/null) != @(|not-installed) ]]; then
  echo 'The server is already installed here' >&2
  exit 1
fi
export DEBIAN_FRONTEND=noninteractive LC_ALL=C
list_files "$old" >"$work/old"
list_files "$new" >"$work/new"

purge() {
  step 'purge' apt-get purge -y vibeshine
  check 'all files are gone' are_absent "$1"
  printf '%s\n' /etc/vibeshine /var/lib/vibeshine >"$work/state"
  check 'the configuration and the profile are gone' are_absent "$work/state"
}

step 'install the new package' apt-get install -y --no-install-recommends "$new"
check_installation "$new"
configure
purge "$work/new"

# Two mistakes in the scripts of packages made with CPack stopped every installation
dpkg-deb -R "$old" "$work/package"
sed -i -e '/systemctl show \\$/{n;s/session-restore@\.service/session-restore@mask-probe.service/}' \
  -e '/^vibeshine_restore_template_is_masked() { /s/@\.service/@mask-probe.service/' "$work"/package/DEBIAN/p*
sed -i 's/^vibeshine_main="\(.*\)"$/vibeshine_main=$(readlink -f "\1")/' "$work/package/DEBIAN/postinst"
chmod 755 "$work"/package/DEBIAN/p*
dpkg-deb -b "$work/package" "$work/old.deb"
old=$work/old.deb

step 'install the older package' apt-get install -y --no-install-recommends "$old"
check_installation "$old"
configure
cp /etc/vibeshine/machine.conf "$work/machine.conf"
find /var/lib/vibeshine | sort >"$work/profile"

step 'upgrade' apt-get install -y --no-install-recommends "$new"
check_installation "$new"
check_service
comm -23 "$work/old" "$work/new" >"$work/obsolete"
check "the $(wc -l <"$work/obsolete") files that only the older package has are gone" are_absent "$work/obsolete"
check 'the configuration is kept' cmp "$work/machine.conf" /etc/vibeshine/machine.conf
check "the $(wc -l <"$work/profile") files of the profile are kept" \
  is_empty "$(comm -23 "$work/profile" <(find /var/lib/vibeshine | sort))"

step 'remove' apt-get remove -y vibeshine
check 'all files are gone' are_absent "$work/new"
check 'no units are left' is_empty "$(systemctl list-units --all --plain --no-legend 'vibeshine*' | grep -v ' not-found ')"
check 'the configuration is kept' cmp "$work/machine.conf" /etc/vibeshine/machine.conf

purge "$work/new"

if ((failures)); then
  printf '\n%s checks failed\n' "$failures"
  exit 1
fi
printf '\nAll checks passed\n'
