#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
# The project development container also installs static BusyBox in the Nix store.
if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0 [--interactive]" \
        "Find a static x86-64 BusyBox with shell job control. Set ASTER_BUSYBOX to check a particular binary."
    exit 0
fi

set -eu
for tool in readelf timeout script; do
	if ! command -v "$tool" >/dev/null; then
		echo "Cannot check BusyBox: $tool is missing." >&2
		exit 1
	fi
done

interactive=false
case ${1:-} in
	--interactive) interactive=true ;;
	"") ;;
	*) echo "Usage: $0 [--interactive]" >&2; exit 2 ;;
esac

probe_dir=$(mktemp -d)
trap 'rm -rf "$probe_dir"' EXIT
check_candidate() {
	[ -f "$1" ] && [ -x "$1" ] || { echo "not an executable file"; return 1; }
	header=$(LC_ALL=C readelf -h -l "$1" 2>/dev/null) || { echo "unreadable ELF headers"; return 1; }
	printf '%s\n' "$header" | grep -Eq '^[[:space:]]*Class:[[:space:]]+ELF64[[:space:]]*$' || {
		echo "ELF64 required"; return 1;
	}
	case $header in *"Advanced Micro Devices X86-64"*) ;; *) echo "x86-64 required"; return 1 ;; esac
	case $header in *INTERP*) echo "static executable required"; return 1 ;; esac
	# The controlling PTY lets ash enable monitor mode in a headless build.
	case $1 in /*) target=$1 ;; *) target=$PWD/$1 ;; esac
	ln -sf "$target" "$probe_dir/busybox"
	if "$interactive"; then
		applets=$("$probe_dir/busybox" --list 2>/dev/null) || { echo "applet list unavailable"; return 1; }
		for applet in ash sh ls cat; do
			printf '%s\n' "$applets" | grep -Fxq "$applet" || { echo "missing applet: $applet"; return 1; }
		done
	fi
	ASTER_PROBE="$probe_dir/busybox" ASTER_MONITOR='
		PATH=/empty
		case $- in *m*) ;; *) exit 1;; esac
		jobs >/dev/null && [ "$(printf "%d" 17)" = 17 ]
	'  \
		timeout 5 script -qec 'exec "$ASTER_PROBE" ash -mc "$ASTER_MONITOR"' \
		/dev/null </dev/null >/dev/null 2>&1 || { echo "ash with job control and built-in printf required"; return 1; }
}

if [ -n "${ASTER_BUSYBOX:-}" ]; then
	if reason=$(check_candidate "$ASTER_BUSYBOX"); then
		printf '%s\n' "$ASTER_BUSYBOX"
		exit 0
	fi
	printf 'Rejected ASTER_BUSYBOX %s: %s\n' "$ASTER_BUSYBOX" "$reason" >&2
	exit 1
fi
for candidate in "$(command -v busybox || :)" /nix/store/*-busybox-*/bin/busybox; do
	if check_candidate "$candidate" >/dev/null; then
		printf '%s\n' "$candidate"
		exit 0
	fi
done
if "$interactive"; then
	echo "Install busybox-static or set ASTER_BUSYBOX to a static x86-64 BusyBox with ash, sh, ls and cat." >&2
	exit 1
fi
echo "Set ASTER_BUSYBOX to a static x86-64 BusyBox with ash and shell job control." >&2
exit 1
