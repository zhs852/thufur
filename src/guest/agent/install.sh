#!/bin/sh
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
# script/build-tools-image injects localized cases at `# Messages` below.
say() {
    case ${LC_ALL:-${LC_MESSAGES:-${LANG:-}}} in
    zh_TW* | zh_HK* | zh_MO* | zh_Hant* | zh-Hant*) language=zh-Hant ;;
    zh*) language=zh-Hans ;;
    ja*) language=ja ;;
    *) language=en ;;
    esac
    case $language.$1 in
    # Messages
    *) format=$1 ;;
    esac
    # shellcheck disable=SC2059 # The format is the message.
    printf "$format\n" "${2-}" >&2
}
if [ "$(id -u)" -ne 0 ]; then
    if [ -t 0 ] && command -v sudo >/dev/null 2>&1; then
        exec sudo /bin/sh "$here/install.sh" "$@"
    elif command -v pkexec >/dev/null 2>&1; then
        exec pkexec /bin/sh "$here/install.sh" "$@"
    fi
    say needsAdministrator
    exit 1
fi
case $(uname -m) in
aarch64 | arm64) arch=aarch64 ;;
x86_64 | amd64) arch=x86_64 ;;
*)
    say unsupportedArchitecture "$(uname -m)"
    exit 1
    ;;
esac
# The image's files may not be executable where it is mounted.
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cp "$here/linux/$arch/thufur-agent" "$work/thufur-agent"
chmod 755 "$work/thufur-agent"
"$work/thufur-agent" "${1:-install}"
# Eject from a detached process after leaving the mount dir, since file
# managers and autorun start this script with cwd inside the image.
if [ "${1:-install}" = install ]; then
    device=$(findmnt -n -o SOURCE --target "$here" 2>/dev/null || true)
    case $device in
    /dev/sr*) setsid sh -c 'cd / && sleep 2 && eject "$1"' sh "$device" </dev/null >/dev/null 2>&1 & ;;
    esac
fi
