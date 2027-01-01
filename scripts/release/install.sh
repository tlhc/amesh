#!/bin/sh
set -eu

tag='@AMESH_RELEASE_TAG@'
repo=https://github.com/tlhc/amesh
release=$repo/releases/download/$tag
target_version=${tag#v}

die() {
    printf 'amesh installer: %s\n' "$*" >&2
    exit 1
}

release_version() {
    case $1 in *'
'*) return 1 ;; esac
    printf '%s\n' "$1" | LC_ALL=C grep -qE '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-(alpha|beta|rc)\.(0|[1-9][0-9]*))?$'
}

action=
case ${1:-} in
    '') ;;
    --migrate) action=migrate ;;
    --in-place) action=in-place ;;
    --keep) exit 0 ;;
    --cleanup) action=cleanup ;;
    *) die 'use --migrate, --in-place, --keep or --cleanup' ;;
esac
[ "$#" -le 1 ] || die 'expected one installation action'
case $tag in
    v*) release_version "$target_version" || die 'use install.sh from a GitHub release' ;;
    *) die 'use install.sh from a GitHub release' ;;
esac
case $(uname -s) in Linux) os=linux ;; Darwin) os=macos ;; *) die 'supported systems are Linux and macOS' ;; esac
case $(uname -m) in
    x86_64|amd64) arch=x86_64 ;;
    aarch64|arm64) arch=arm64 ;;
    *) die 'supported architectures are x86_64 and arm64' ;;
esac

: "${HOME:?HOME is required}"
case $HOME in /*) ;; *) die 'HOME must be absolute' ;; esac
local_root=$HOME/.local
local_bin=$local_root/bin/amesh
doc=$local_root/share/doc/amesh
receipt=$local_root/bin/.amesh-release-install
cargo_home=${CARGO_HOME:-$HOME/.cargo}
bind=${AMESH_BIND:-127.0.0.1:8378}
case $bind in
    0.0.0.0:*) health_bind=127.0.0.1:${bind#*:} ;;
    '[::]:'*) health_bind="[::1]:${bind##*:}" ;;
    *) health_bind=$bind ;;
esac

quote() {
    printf "'"
    printf '%s' "$1" | sed "s/'/'\\\\''/g"
    printf "'"
}

shim() {
    printf '#!/bin/sh\n# amesh release installer forwarding entry\nexec '
    quote "$local_bin"
    printf ' "$@"\n'
}

find_cargo() {
    root=
    default_root=$(command -v amesh 2>/dev/null || :)
    case $default_root in */bin/amesh) default_root=${default_root%/bin/amesh} ;; *) default_root= ;; esac
    for candidate in "${CARGO_INSTALL_ROOT:-}" "$default_root" "$cargo_home" "$local_root"; do
        [ -n "$candidate" ] || continue
        if [ "$candidate/bin/amesh" = "$local_bin" ] && [ -f "$receipt" ]; then continue; fi
        path=$candidate/bin/amesh
        if [ ! -e "$path" ] && [ ! -L "$path" ]; then
            continue
        fi
        if [ -n "$root" ]; then
            [ "$(cd "$candidate" && pwd -P)" = "$root" ] && continue
            die "multiple installations found at $root and $candidate"
        fi
        root=$(cd "$candidate" && pwd -P)
        old=$root/bin/amesh
        old_alias=$path
    done
    if [ -z "$root" ]; then
        if command -v cargo >/dev/null && cargo install --list 2>/dev/null | grep -q '^amesh v'; then
            die 'Cargo reports an amesh installation. Rerun with its CARGO_INSTALL_ROOT.'
        fi
        existing=$(command -v amesh 2>/dev/null || :)
        [ -z "$existing" ] || [ "$existing" = "$local_bin" ] || die "unknown installation at $existing"
        return
    fi
    if [ ! -f "$old" ] || [ -L "$old" ] || [ ! -x "$old" ]; then
        die "unknown installation at $old"
    fi
    command -v cargo >/dev/null || die "Cargo is required to identify $old"
    listings=$(cargo install --list --root "$root") || die "cannot read Cargo registrations at $root"
    registration=$(printf '%s\n' "$listings" | awk '/^amesh v/{match($0,/\(.*\)/); if (RLENGTH) print substr($0,RSTART+1,RLENGTH-2); found=1; next} found && /^ +amesh$/ {print "amesh"; found=0; next} /^[^ ]/{found=0}')
    source=$(printf '%s\n' "$registration" | sed -n '1p')
    [ "$(printf '%s\n' "$registration" | sed -n '2p')" = amesh ] || die "Cargo does not own $old"
    case $source in
        "$repo"|"$repo.git"|"$repo"\?*|"$repo.git"\?*|"$repo"#*|"$repo.git"#*) ;;
        *)
            [ -n "$source" ] && [ -d "$source" ] || die "unrecognised Cargo source for $old: $source"
            origin=$(git -C "$source" remote get-url origin 2>/dev/null || :)
            case $origin in "$repo"|"$repo.git"|git@github.com:tlhc/amesh|git@github.com:tlhc/amesh.git) ;; *)
                die "unrecognised Cargo checkout for $old: $source" ;;
            esac
            ;;
    esac
}

no_newer() {
    release_version "$1" && release_version "$2" || return 1
    LC_ALL=C awk -v installed="$1" -v target="$2" '
        function cmp(x,y) {
            if (length(x) != length(y)) return length(x) < length(y) ? -1 : 1
            return "v" x < "v" y ? -1 : ("v" x > "v" y ? 1 : 0)
        }
        function rank(stage) { return stage == "alpha" ? 0 : stage == "beta" ? 1 : stage == "rc" ? 2 : 3 }
        BEGIN {
            split(installed,x,"-"); split(target,y,"-")
            split(x[1],a,"."); split(y[1],b,".")
            for (i=1;i<=3;i++) {
                d=cmp(a[i],b[i])
                if (d) exit (d>0)
            }
            split(x[2],a,"."); split(y[2],b,".")
            r=rank(a[1]); s=rank(b[1])
            if (r!=s) exit (r>s)
            if (r==3) exit 0
            exit (cmp(a[2],b[2])>0)
        }'
}

version_of() {
    line=$("$1" --version 2>/dev/null) || return 1
    case $line in 'amesh '*) printf '%s\n' "${line#amesh }" ;; *) return 1 ;; esac
}

inode() {
    if [ "$os" = macos ]; then stat -f %i "$1"; else stat -c %i "$1"; fi
}

health() {
    curl --noproxy '*' -gfsS --connect-timeout 1 --max-time 2 "http://$health_bind/health" 2>/dev/null
}

old_hub() {
    case $1 in *'"name":"amesh"'*) ;; *) return 1 ;; esac
    case $1 in *'"build":"'${2}:*) return 0 ;; *) return 1 ;; esac
}

verify_hub() {
    expected_inode=$(inode "$1")
    count=0
    while [ "$count" -lt 30 ]; do
        current=$(health || :)
        if old_hub "$current" "$expected_inode"; then
            case $current in *\"version\":\"$target_version\"*) return ;; esac
        fi
        count=$((count + 1))
        sleep 1
    done
    die "hub handoff was not confirmed at $health_bind. Check AMESH_BIND and rerun the installer."
}

quiet_clients() {
    command -v pgrep >/dev/null && command -v lsof >/dev/null || return 1
    pgrep -u "$(id -u)" -x 'amesh|pi|codex|claude|opencode' >/dev/null && return 1
    test "$?" = 1 || return 1
    lsof -t -- "$old" >/dev/null 2>&1 && return 1
    test "$?" = 1
}

remaining_references() {
    for file in \
        "$HOME/.profile" "$HOME/.zshrc" "$HOME/.bashrc" "$HOME/.bash_profile" \
        "$HOME/.claude/settings.json" "$HOME/.claude/.claude.json" \
        "$HOME/.codex/hooks.json" "$HOME/.codex/config.toml" \
        "$HOME/.pi/agent/extensions/amesh.ts" \
        "$HOME/.config/opencode/plugins/amesh/server.js" "$HOME/.config/opencode/plugins/amesh.js" \
        "$HOME/.claude.json" "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/settings.json" \
        "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/.claude.json" \
        "${CODEX_HOME:-$HOME/.codex}/hooks.json" "${CODEX_HOME:-$HOME/.codex}/config.toml" \
        "${PI_CODING_AGENT_DIR:-$HOME/.pi/agent}/extensions/amesh.ts" \
        "${OPENCODE_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/opencode}/plugins/amesh.js" \
        "${OPENCODE_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/opencode}/plugins/amesh/server.js"; do
        [ -f "$file" ] || continue
        grep -Fl -e "$old" -e "$old_alias" -- "$file" || [ "$?" = 1 ] || return 1
    done
    for directory in "$HOME/Library/LaunchAgents" "${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"; do
        [ -d "$directory" ] || continue
        find "$directory" \( -type f -o -type l \) -exec sh -c '
            old=$1 alias=$2
            shift 2
            grep -Fl -e "$old" -e "$alias" -- "$@" || [ "$?" = 1 ]
        ' sh "$old" "$old_alias" {} + || return 1
    done
    if command -v crontab >/dev/null; then
        if crontab -l 2>/dev/null | grep -Fq -e "$old" -e "$old_alias"; then
            printf '%s\n' 'user crontab'
        fi
    fi
}

confirm_cleanup_version() {
    cargo_version=$(version_of "$old" || :)
    local_version=$(version_of "$local_bin" || :)
    if no_newer "$cargo_version" "$local_version"; then return 0; fi
    if ! ( : </dev/tty ) 2>/dev/null; then
        die "Cargo amesh ${cargo_version:-with unknown version} preserved; local version is ${local_version:-unknown}."
    fi
    printf 'Cargo amesh: %s. Local amesh: %s. Remove the Cargo entry? [y/N] ' \
        "${cargo_version:-unknown}" "${local_version:-unknown}" >/dev/tty
    read -r confirm </dev/tty || return 1
    case $confirm in y|Y) return 0 ;; *) return 1 ;; esac
}

cleanup_cargo() {
    quiet_clients || die "close the hub and clients that may still use $old, then rerun --cleanup"
    references=$(remaining_references) || die 'could not check references to the old installation'
    [ -z "$references" ] || die "old path $old is still referenced in:
$references"
    cargo uninstall --root "$root" amesh
}

fetch_assets() {
    name=amesh-$tag-$os-$arch
    asset=$name.tar.gz
    curl -fsSL "$release/SHA256SUMS" -o "$scratch/SHA256SUMS"
    curl -fsSL "$release/$asset" -o "$scratch/$asset"
    awk -v asset="$asset" '$2 == asset {print; found++} END {if (found != 1) exit 1}' \
        "$scratch/SHA256SUMS" > "$scratch/checksum" || die "checksum missing for $asset"
    if command -v sha256sum >/dev/null; then
        (cd "$scratch" && sha256sum -c checksum)
    else
        (cd "$scratch" && shasum -a 256 -c checksum)
    fi
    tar -xzf "$scratch/$asset" -C "$scratch"
    bundle=$scratch/$name
    [ "$(version_of "$bundle/amesh")" = "$target_version" ] || die "downloaded binary did not report $target_version"
}

install_local() {
    mkdir -p "$local_root/bin" "$doc/docs"
    [ ! -L "$doc" ] && [ ! -L "$doc/docs" ] || die "document destination is a symlink: $doc"
    if [ ! -e "$receipt" ]; then
        (umask 077; set -C; printf '%s\n' 'amesh release installer v1' > "$receipt")
    fi
    staged=$(mktemp "$local_root/bin/.amesh-install.XXXXXXXX")
    install -m 755 "$bundle/amesh" "$staged"
    mv -f "$staged" "$local_bin"
    staged=
    install -m 644 "$bundle/README.md" "$bundle/LICENSE" "$bundle/THIRD-PARTY-NOTICES" "$doc/"
    install -m 644 "$bundle/docs/"* "$doc/docs/"
}

find_cargo
cargo_at_destination=false
if [ -n "$root" ] && [ "$root" = "$(cd "$local_root" 2>/dev/null && pwd -P)" ]; then
    cargo_at_destination=true
fi
[ ! -L "$local_bin" ] && [ ! -L "$receipt" ] || die "unrecognised local installation at $local_bin"
if ! "$cargo_at_destination" && { [ -e "$local_bin" ] || [ -e "$receipt" ]; }; then
    [ -f "$receipt" ] && [ "$(cat "$receipt")" = 'amesh release installer v1' ] \
        || die "unrecognised local installation at $local_bin"
    [ ! -e "$local_bin" ] || [ -f "$local_bin" ] || die "invalid executable path $local_bin"
fi

forwarded=false
known_hub=
if [ -n "$root" ]; then
    if shim | cmp -s - "$old"; then
        forwarded=true
        [ -x "$local_bin" ] || die "$old is forwarding to a missing $local_bin"
    else
        old_inode=$(inode "$old")
        current=$(health || :)
        if old_hub "$current" "$old_inode"; then known_hub=$old; fi
    fi
fi

if [ "$action" = cleanup ]; then
    [ -n "$root" ] && [ -x "$local_bin" ] || die 'no Cargo migration to clean up'
    "$cargo_at_destination" && die 'Cargo already manages the target path. Use --in-place to upgrade.'
    if confirm_cleanup_version; then cleanup_cargo; fi
    exit 0
fi

installed=
if [ -n "$root" ]; then
    installed=$(version_of "$old" || :)
elif [ -x "$local_bin" ]; then
    installed=$(version_of "$local_bin" || :)
fi

if [ -n "$root" ] || [ -x "$local_bin" ]; then
    default=
    if no_newer "$installed" "$target_version"; then
        default=1
        if "$cargo_at_destination"; then default=2; fi
    fi
    if [ -n "$root" ] && ! "$cargo_at_destination" && [ -x "$local_bin" ] && [ "$action" != in-place ]; then
        local_version=$(version_of "$local_bin" || :)
        if ! no_newer "$local_version" "$target_version"; then
            printf 'Local amesh at %s also exists, version %s.\n' "$local_bin" "${local_version:-unknown}" >&2
            default=
        fi
    fi
    if [ -n "$root" ] && [ -z "$action" ] || [ -z "$default" ]; then
        if [ -n "$action" ] && [ -n "$default" ]; then
            :
        else
            if ! ( : </dev/tty ) 2>/dev/null; then
                die "existing amesh ${installed:-with unknown version} preserved. Comparable releases accept --migrate or --in-place."
            fi
            printf 'Existing amesh: %s. Target: %s\n' "${installed:-unknown}" "$target_version" >/dev/tty
            if [ -n "$root" ]; then
                if "$cargo_at_destination"; then
                    printf '2) Upgrade in place at ~/.local/bin   3) Keep current\n' >/dev/tty
                else
                    printf '1) Migrate to ~/.local/bin   2) Upgrade in place   3) Keep current\n' >/dev/tty
                fi
                printf 'Select [%s]: ' "${default:-3}" >/dev/tty
                read -r selected </dev/tty || exit 1
                case ${selected:-${default:-3}} in
                    1) action=migrate ;; 2) action=in-place ;; 3) exit 0 ;; *) die 'choose 1, 2 or 3' ;;
                esac
            else
                printf 'Replace the existing local version? [y/N] ' >/dev/tty
                read -r selected </dev/tty || exit 1
                case $selected in y|Y) ;; *) exit 0 ;; esac
            fi
        fi
    fi
fi

[ -n "$root" ] || [ "$action" != in-place ] || die 'no recognised Cargo installation'
if "$cargo_at_destination" && [ "$action" != in-place ]; then
    die 'Cargo already manages the target path. Use --in-place to upgrade.'
fi
if [ "$action" = in-place ]; then
    "$forwarded" && die 'Cargo migration already started. Complete it with --migrate.'
    cargo install --locked --force --git "$repo.git" \
        --tag "$tag" --root "$root" amesh
    [ "$(version_of "$old")" = "$target_version" ] || die 'Cargo build reported the wrong version'
    if [ -n "$known_hub" ]; then verify_hub "$old"; fi
    "$old" setup --from "$old"
    exit 0
fi

scratch=$(mktemp -d)
staged=
trap 'if [ -n "$staged" ]; then rm -f "$staged"; fi; rm -rf "$scratch"' EXIT
trap 'exit 1' HUP INT TERM
fetch_assets
if [ -x "$local_bin" ]; then
    local_before=$(health || :)
    if old_hub "$local_before" "$(inode "$local_bin")"; then known_hub=$local_bin; fi
fi
if [ -d "$doc" ] && [ ! -f "$receipt" ]; then die "unrecognised document directory $doc"; fi
install_local
if [ -n "$root" ]; then
    if [ -z "$known_hub" ] && quiet_clients && ! "$forwarded"; then
        "$local_bin" setup --from "$old"
        references=$(remaining_references) || die 'could not check references to the old installation'
        if [ -z "$references" ] && ( : </dev/tty ) 2>/dev/null; then
            printf 'Remove the old Cargo entry %s after all clients are closed? [y/N] ' "$old" >/dev/tty
            read -r remove </dev/tty || remove=
            case $remove in y|Y) if confirm_cleanup_version; then cleanup_cargo; root=; fi ;; esac
        elif [ -n "$references" ]; then
            printf 'Old path still referenced by:\n%s\n' "$references" >&2
        fi
    else
        if ! "$forwarded"; then
            staged=$(mktemp "$root/bin/.amesh-install.XXXXXXXX")
            shim > "$staged"
            chmod 755 "$staged"
            mv -f "$staged" "$old"
            staged=
        fi
        if [ -n "$known_hub" ]; then verify_hub "$local_bin"; fi
        "$local_bin" setup --from "$old"
    fi
else
    if [ -n "$known_hub" ]; then verify_hub "$local_bin"; fi
    "$local_bin" setup --from "$local_bin"
fi

printf 'Installed %s at %s\n' "$target_version" "$local_bin"
if [ -n "$root" ]; then
    printf 'Cargo entry at %s is pending cleanup. When old clients and references are gone, rerun with --cleanup.\n' "$old"
fi
if [ "$(command -v amesh 2>/dev/null || :)" != "$local_bin" ]; then
    printf "Put amesh first in PATH: export PATH=\"%s/bin:\$PATH\"\n" "$local_root"
fi
[ -n "$installed" ] || printf 'Next step: amesh setup\n'
[ -z "$installed" ] || printf 'Open agent sessions keep their old clients until reopened (OpenCode: opencode reload).\n'
