# shellcheck shell=bash
# shellcheck disable=SC2154 # root, unit names, os_family and the shared functions come from install-server.sh
# `refresh` for scripts/install-server.sh, which sources this file: an update
# from the Software page also brings the service files, the server commands, the
# backup job and the installer program of its release.
#
# The instance's installer runs these steps through sudo:
#   prepare  before the pause: check the release's own files and unpack them
#   apply    in the pause: keep the files in place now, then install the new ones
#   undo     when the update switches back: put the kept files back
#   finalize after the install result is committed: discard the prepared and kept files
# Everything here runs as root on files an unprivileged account handed over, so
# nothing is used before its release proof is checked on a private copy.
server_tools_record=$root/server-tools.json
server_tools_dir() { printf '%s/server-tools' "$(instance_dir "$1")"; }

# policy_digest <release trust file> <channel> [<approved digest>]: the publisher, key
# and channel, independent of the lowest tag on that channel.
policy_digest() {
    python3 -I - "$@" <<'PY'
import hashlib, json, sys

def digest(trust):
    return hashlib.sha256(json.dumps(trust, sort_keys=True).encode()).hexdigest()

trust = json.load(open(sys.argv[1], encoding="utf-8"))
trust.pop("minimum_tag")
origin = trust.pop("changed_by")
trust.pop("changed_at")
approved = digest({**trust, "channel": sys.argv[2]})
if len(sys.argv) == 4 and sys.argv[3] != approved:
    # An original CLI trust record already records root's choice of channel.
    # An older approval paired with a Software trust record needs root to confirm it.
    if not origin.startswith("terminal-uid:") or sys.argv[3] != digest(trust):
        sys.exit(1)
print(approved)
PY
}
# approve_server_tools <instance>: only `installer` calls this, and only a person
# with root runs that. The Software page can replace the release trust, so
# without this a taken-over Bilibi could name its own publisher and become root.
approve_server_tools() {
    local work channel
    work=$(server_tools_dir "$1")
    [[ ! -L $work ]] || fail 'the server tools folder cannot be a symbolic link'
    install -d -m 0700 -o root -g root "$work"
    # The copy this run checked its installer against, so the trust a person
    # accepts is the one that was checked, even if the file changed meanwhile.
    [[ -n $pinned_policy ]] || fail 'the release trust of this run was not kept'
    channel=$(python3 -I "$release_proof" trust-channel --trust "$pinned_policy")
    policy_digest "$pinned_policy" "$channel" >"$work/approved"
    # Tools a person installs count as unknown, so the next update applies its own.
    # What an earlier update prepared or kept is from before them: it is not used.
    rm -rf -- "$server_tools_record" "$work/next" "$work/previous.tar"
}
# tools_built <record>: when the tools it names were made; 0 when there is none.
tools_built() { python3 -I -c 'import json,sys; print(int(json.load(open(sys.argv[1]))["built"]))' "$1" 2>/dev/null || echo 0; }

# refresh <instance> prepare|apply|undo|finalize: the installer service is sandboxed, and
# AppArmor profiles cannot be loaded from inside it, so systemd runs the step.
refresh() {
    local instance=${1:-} step=${2:-} limit=120
    need_root refresh
    instance_exists "$instance" || fail "no instance named $instance" '' NO_INSTANCE
    case $step in
        prepare|apply|undo|finalize) ;;
        *) usage ;;
    esac
    [[ $step != prepare ]] || limit=900
    if run_refresh_step "$instance" "$step" "$limit"; then
        cat "$(refresh_said "$instance")"
        return 0
    fi
    cat "$(refresh_said "$instance")" >&2 || true
    [[ $step != apply ]] || run_refresh_step "$instance" undo 120 || true
    exit 1
}
# The step writes what it says to a file only root can read. systemd-run --pipe
# would pass it this process's pipes, which SELinux refuses to systemd.
refresh_said() { printf '/run/bilibi-refresh-%s' "$1"; }
run_refresh_step() { # <instance> <step> <seconds>
    rm -f -- "$(refresh_said "$1")"
    systemd-run --quiet --collect --wait -p "RuntimeMaxSec=$3" "$root/install-server.sh" refresh-step "$1" "$2" </dev/null >>"$log" 2>&1
}
refresh_step() {
    local instance=${1:-} step=${2:-} work wait=45
    need_root refresh-step
    instance_exists "$instance" || fail "no instance named $instance" '' NO_INSTANCE
    umask 077
    exec >"$(refresh_said "$instance")" 2>&1
    umask 022
    [[ $step != prepare ]] || wait=600
    # A backup or another run may hold the lock; a paused instance cannot wait long.
    exec {run_lock_fd}>>"$run_lock"
    flock -w "$wait" "$run_lock_fd" || fail 'a backup or another server command was still working' 'the next update brings them'
    work=$(server_tools_dir "$instance")
    case $step in
        prepare) prepare_server_tools "$instance" "$work" ;;
        apply)
            [[ -f $work/next/scripts/install-server.sh ]] || fail 'the new server tools were not prepared'
            # Another instance may have installed newer ones since `prepare`.
            if (($(tools_built "$work/next/record.json") < $(tools_built "$server_tools_record"))); then
                say 'This server already has newer server tools.'
                return 0
            fi
            # The new release's own script knows what it installs.
            "$work/next/scripts/install-server.sh" refresh-install "$instance"
            ;;
        undo) undo_server_tools "$work" ;;
        finalize) rm -rf -- "$work/next" "$work/previous.tar" ;;
        *) usage ;;
    esac
}

prepare_server_tools() {
    local instance=$1 work=$2 target tag built file channel accepted approved
    local files=()
    [[ -d $work && ! -L $work && -f $work/approved ]] ||
        fail 'no person has allowed updates to change the server tools yet' "run the installer command once on the server: $server_tools_guide" TOOLS_NOT_APPROVED
    rm -rf -- "$work/next" "$work/new" "$work/previous.tar"
    install -d -m 0700 -o root -g root "$work/new"
    staging=$work/new
    trap 'rm -rf -- "$staging"' EXIT
    # One private copy of the policy is compared and then used, so it cannot
    # change in between.
    pinned_policy=$staging/release.json
    install -m 0600 -o root -g root "$(release_policy "$instance")" "$pinned_policy"
    accepted=$(cat "$work/approved")
    if ! channel=$(python3 -I "$release_proof" trust-channel --trust "$pinned_policy") ||
        ! approved=$(policy_digest "$pinned_policy" "$channel" "$accepted"); then
        fail 'the release publisher and channel need confirmation for server updates' "run the installer command once on the server: $server_tools_guide" TOOLS_NOT_APPROVED
    fi
    if [[ $approved != "$accepted" ]]; then
        printf '%s\n' "$approved" >"$staging/approved"
        mv -T "$staging/approved" "$work/approved"
    fi
    # The tag root itself recorded for this update, never one from the request.
    tag=$(python3 -I - "$channel" "$(release_state "$instance")" <<'PY'
import json, sys
with open(sys.argv[2], encoding="utf-8") as state:
    print(json.load(state)["highest"][sys.argv[1]]["tag"])
PY
    ) || fail 'the release in this update was not recorded'
    target=$(uname -m)-unknown-linux-gnu
    files=(bilibi-server-tools.tar.gz "bilibi-installer-$target")
    take_handed_over "$(instance_dir "$instance")/incoming" "$staging" "${files[@]}" || fail 'the server tools of this release could not be read'
    [[ -f $staging/${files[0]} ]] || fail 'this release came without its server tools'
    for file in "${files[@]}"; do
        [[ -f $staging/$file ]] || continue
        local kind=installer proof=''
        [[ $file != bilibi-server-tools.tar.gz ]] || kind=server-tools
        [[ ! -f $staging/$file.proof.json ]] || proof=$staging/$file.proof.json
        (verify_provenance "$instance" "$staging/$file" "$tag" "$kind" "$(artifact_target "$kind" "$file")" "$proof") >>"$log" 2>&1 ||
            fail "the release proof of $file did not verify" "read $log"
    done
    built=$(unpack_server_tools "$staging/${files[0]}" "$staging/scripts-of-release") || fail 'the server tools archive could not be unpacked'
    [[ -f $staging/scripts-of-release/scripts/lib/server-tools.sh ]] ||
        fail 'this release is from before updates could bring server tools'
    # Instances share these files. Never go back to an older set because one
    # instance is behind another.
    if ((built < $(tools_built "$server_tools_record"))); then
        say 'This server already has newer server tools.'
        return 0
    fi
    # Packages a new release needs are installed while people can still work.
    "$staging/scripts-of-release/scripts/install-server.sh" refresh-packages >>"$log" 2>&1 ||
        fail 'the packages the new server tools need could not be installed' "read $log"
    [[ ! -f $staging/${files[1]} ]] || install -m 0755 -o root -g root "$staging/${files[1]}" "$staging/scripts-of-release/installer"
    printf '{"built": %s, "tag": "%s"}\n' "$built" "$tag" >"$staging/scripts-of-release/record.json"
    mv -T "$staging/scripts-of-release" "$work/next"
    say ready
}
# take_handed_over <incoming folder> <private folder> <name...>: copy the named
# files and their proofs, following no link and reading only regular files.
take_handed_over() {
    python3 -I - "$@" <<'PY'
import os, shutil, stat, sys
incoming, private, *names = sys.argv[1:]
flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC
try:
    folder = os.open("server-tools", flags | os.O_DIRECTORY, dir_fd=os.open(incoming, flags | os.O_DIRECTORY))
except FileNotFoundError:
    sys.exit(0)
for name in names:
    for wanted, limit in ((name, 256 << 20), (name + ".proof.json", 64 << 10)):
        try:
            source = os.open(wanted, flags, dir_fd=folder)
        except FileNotFoundError:
            continue
        with os.fdopen(source, "rb") as opened, open(os.path.join(private, wanted), "xb") as copy:
            info = os.fstat(opened.fileno())
            if not stat.S_ISREG(info.st_mode) or info.st_size > limit:
                sys.exit(f"{wanted} is not a file this server takes")
            left = limit
            while left and (block := opened.read(min(left, 1 << 20))):
                copy.write(block)
                left -= len(block)
PY
}
# unpack_server_tools <archive> <folder>: the scripts folder of a verified
# archive. Prints when the archive was made, which orders tools of any channel.
unpack_server_tools() {
    python3 -I - "$1" "$2" <<'PY'
from pathlib import Path, PurePosixPath
import sys, tarfile
target, built = Path(sys.argv[2]), 0
with tarfile.open(sys.argv[1], "r:gz") as archive:
    for member in archive:
        parts = PurePosixPath(member.name).parts
        if member.isdir():
            continue
        if not member.isfile() or parts[0] != "scripts" or ".." in parts or member.size > 16 << 20:
            sys.exit(f"unexpected entry in the server tools: {member.name}")
        file = target.joinpath(*parts)
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_bytes(archive.extractfile(member).read())
        file.chmod(0o755 if file.suffix == ".sh" else 0o644)
        built = max(built, int(member.mtime))
if not (target / "scripts/install-server.sh").is_file():
    sys.exit("the archive has no scripts/install-server.sh")
print(built)
PY
}

# refresh-install <instance>: run from the new release's unpacked tools, while
# the instance is stopped. What it installs is what `installer` installs.
install_server_tools() {
    local instance=$1 work next bin
    need_root refresh-install
    work=$(server_tools_dir "$instance"); next=$work/next; bin=$(installer_bin "$instance")
    [[ $here == "$next/scripts" ]] || usage
    # An update resumed after a restart keeps the first copy: it is the older one.
    if [[ ! -f $work/previous.tar ]]; then
        local kept=() file
        for file in /etc/systemd/system/bilibi{,-installer,-backup,-watch}@.{service,path,timer} /etc/apparmor.d/bilibi \
            /etc/sudoers.d/bilibi-build /usr/local/bin/bilibi "$root"/{install-server.sh,release-proof.py,lib,server-tools.json} "$bin"; do
            [[ ! -e $file ]] || kept+=("${file#/}")
        done
        tar -C / -cpf "$work/previous.tar.new" "${kept[@]}"
        mv -T "$work/previous.tar.new" "$work/previous.tar"
    fi
    install -m 0644 -o root -g root "$next/record.json" "$server_tools_record"
    install_unit
    ensure_instance_access "$instance"
    install_bilibi_command
    install_release_proof
    retire_worker
    ensure_current_link "$instance"
    # The running installer keeps its open program; the next job starts this one.
    if [[ -f $next/installer ]]; then
        install -m 0755 -o root -g root "$next/installer" "$bin.new" && mv -T "$bin.new" "$bin"
    fi
    start_backups "$instance"
    say 'Updated the service file, the server tools and the backup job.'
}
undo_server_tools() {
    local work=$1
    [[ -f $work/previous.tar ]] || { say 'The server tools did not change.'; return 0; }
    # Another instance's update may have installed newer ones since.
    if ! cmp -s "$work/next/record.json" "$server_tools_record"; then
        say 'The server tools changed again since, so they were left as they are.'
        return 0
    fi
    rm -f -- "$server_tools_record"
    tar -C / -xpf "$work/previous.tar" || fail 'the earlier server tools could not be put back' "they are in $work/previous.tar"
    rm -f -- "$work/previous.tar"
    systemctl daemon-reload
    [[ ! -f /etc/apparmor.d/bilibi || ! -d /sys/kernel/security/apparmor ]] || apparmor_parser -r /etc/apparmor.d/bilibi >>"$log" 2>&1 || true
    say 'Put the earlier service file and server tools back.'
}
