#!/bin/sh
# Installs or updates tide-server on a Linux machine with systemd:
#
#   curl -fsSL https://raw.githubusercontent.com/stonejing/tide/main/deploy/install.sh | sudo sh
#
# Options (after `sh -s --` when piped):
#   --listen ADDR:PORT   where to listen (default 127.0.0.1:18130)
#   --data DIR           where the files are kept (default /srv/tide)
#   --version X.Y.Z      this version instead of the newest
#   --uninstall          remove the program; files and token stay
#
# Run from an unpacked release archive, it installs the binary next to it and
# downloads nothing. Running it again updates the program and keeps the rest.
set -eu

REPO=stonejing/tide
BIN=/usr/local/bin/tide-server
UNIT=/etc/systemd/system/tide-server.service
TOKEN=/etc/tide/token

say() { printf '%s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

unit_option() { # the value of --$1 in the installed unit
    [ ! -f "$UNIT" ] || sed -n "s|^ExecStart=.* --$1[ =]\([^ ]*\).*|\1|p" "$UNIT" | head -n 1
}

answers() { # waits for the server to answer on $1
    case $1 in
        0.0.0.0:* | \[::\]:*) url="http://127.0.0.1:${1##*:}/" ;;
        *) url="http://$1/" ;;
    esac
    i=0
    while [ $i -lt 20 ]; do
        if curl -fs --noproxy '*' -o /dev/null --max-time 2 "$url"; then return 0; fi
        i=$((i + 1))
        sleep 0.5
    done
    return 1
}

main() {
    listen='' data='' version='' uninstall=''
    while [ $# -gt 0 ]; do
        case $1 in
            --listen | --data | --version)
                [ $# -ge 2 ] || die "$1 needs a value"
                case $1 in
                    --listen) listen=$2 ;;
                    --data) data=$2 ;;
                    --version) version=${2#v} ;;
                esac
                shift 2 ;;
            --uninstall) uninstall=1; shift ;;
            *) die "unknown option $1" ;;
        esac
    done

    [ "$(uname -s)" = Linux ] || die "this installs on Linux only"
    [ "$(id -u)" = 0 ] || die "run it as root (sudo)"
    command -v systemctl >/dev/null || die "systemd is needed; use the Docker image instead"
    command -v curl >/dev/null || die "curl is needed"

    if [ -n "$uninstall" ]; then
        kept=$(unit_option data)
        systemctl disable --now tide-server 2>/dev/null || true
        rm -f "$BIN" "$UNIT"
        systemctl daemon-reload
        say "Removed. The files in ${kept:-/srv/tide} and the token in $TOKEN are still there."
        return
    fi

    case $listen in
        '' | *:*[0-9]) ;;
        *) die "--listen must be ADDR:PORT" ;;
    esac
    case $listen$data in
        *[!A-Za-z0-9/._:@+\[\]-]*) die "--listen and --data may not have spaces or special characters" ;;
    esac
    case $data in
        '' | /?*) ;;
        *) die "--data must be a full path" ;;
    esac
    case $data/ in
        /home/* | /root/*) die "the service cannot see home directories: use another folder for --data" ;;
    esac

    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT

    here=
    case $0 in
        *install.sh) here=$(cd "$(dirname "$0")" && pwd) ;;
    esac
    if [ -z "$version" ] && [ -n "$here" ] && [ -f "$here/tide-server" ]; then
        files=$here
    else
        case $(uname -m) in
            x86_64 | amd64) arch=x86_64 ;;
            aarch64 | arm64) arch=aarch64 ;;
            *) die "there is no build for $(uname -m)" ;;
        esac
        archive=tide-server-linux-$arch.tar.gz
        if [ -n "$version" ]; then
            from=https://github.com/$REPO/releases/download/v$version
        else
            from=https://github.com/$REPO/releases/latest/download
        fi
        say "Downloading $from/$archive"
        curl -fSL --retry 3 -o "$tmp/$archive" "$from/$archive"
        curl -fsSL --retry 3 -o "$tmp/SHA256SUMS" "$from/SHA256SUMS"
        (cd "$tmp" && grep " $archive\$" SHA256SUMS | sha256sum -c - >/dev/null) ||
            die "the download does not match its checksum"
        mkdir "$tmp/files"
        tar -xzf "$tmp/$archive" -C "$tmp/files" --strip-components=1
        files=$tmp/files
    fi
    chmod +x "$files/tide-server" 2>/dev/null || true
    "$files/tide-server" --version >/dev/null || die "the program does not run on this machine"

    was_listen=$(unit_option listen)
    was_data=$(unit_option data)
    rewrite=
    if [ ! -f "$UNIT" ] || [ -n "$listen$data" ]; then rewrite=1; fi
    listen=${listen:-${was_listen:-127.0.0.1:18130}}
    data=${data:-${was_data:-/srv/tide}}

    if ! id tide >/dev/null 2>&1; then
        useradd --system --user-group --no-create-home --shell "$(command -v nologin || echo /bin/false)" tide
    fi
    if [ ! -d "$data" ] || [ -z "$(ls -A "$data")" ]; then
        mkdir -p "$data"
        chown tide:tide "$data"
        chmod 750 "$data"
    fi

    old=
    if [ -f "$BIN" ]; then
        old=$tmp/tide-server.old
        cp -p "$BIN" "$old"
    fi
    install -m 755 "$files/tide-server" "$BIN"

    new_token=
    if [ ! -s "$TOKEN" ]; then
        rm -f "$TOKEN"
        mkdir -p "$(dirname "$TOKEN")"
        "$BIN" --token-file "$TOKEN" token >/dev/null
        chown tide "$TOKEN"
        chmod 600 "$TOKEN"
        new_token=1
    fi

    # A unit already there is kept as it is unless options change it.
    if [ -n "$rewrite" ]; then
        if [ -f "$UNIT" ]; then cp -p "$UNIT" "$UNIT.bak"; fi
        sed -e "s|/srv/tide|$data|g" -e "s|127\.0\.0\.1:18130|$listen|g" "$files/tide-server.service" >"$UNIT"
        chmod 644 "$UNIT"
    fi
    systemctl daemon-reload
    systemctl enable tide-server >/dev/null 2>&1
    systemctl restart tide-server || true

    if ! answers "$listen"; then
        journalctl -u tide-server -n 20 --no-pager >&2 || true
        if [ -n "$old" ]; then
            install -m 755 "$old" "$BIN"
            if [ -n "$rewrite" ] && [ -f "$UNIT.bak" ]; then
                mv "$UNIT.bak" "$UNIT"
                systemctl daemon-reload
            fi
            systemctl restart tide-server || true
            die "the new version did not answer on $listen; put the old one back"
        fi
        die "the server did not answer on $listen; its log is above"
    fi

    say ""
    say "$("$BIN" --version) is running on $listen, files in $data."
    if [ -n "$new_token" ]; then
        say "Access token (clients and the web page ask for it; like a password):"
        say ""
        say "    $(cat "$TOKEN")"
        say ""
        say "To see it again: sudo tide-server token"
        case $listen in
            127.* | localhost:* | \[::1\]:*)
                say "Next: put HTTPS in front of it, with Caddy or nginx. Examples:"
                say "  https://github.com/$REPO/tree/main/deploy" ;;
        esac
    fi
}

main "$@"
