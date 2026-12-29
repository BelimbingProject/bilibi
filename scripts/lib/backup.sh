# shellcheck shell=bash
# shellcheck disable=SC2154 # root, unit_name, installer_unit, installer_path and pg_bin come from install-server.sh
# `backup` and `restore` for scripts/install-server.sh, which sources this file.
# The work on the files and the database is in backup.py beside it; this part
# pauses the instance and puts it back. The guide: docs/backup-and-restore.md.
backup_unit='bilibi-backup@'
env_file= # set only while a restore runs the program against the restored database

backup_tool() { # <instance> <command...>
    local instance=$1; shift
    python3 -I "$here/lib/backup.py" --instance "$(instance_dir "$instance")" --tools "$pg_bin" \
        --account "$(instance_account a "$instance")" "$@"
}
# start_backups <instance>: the hourly timer that takes the nightly backup, and
# the file that tells the Software page this server has one.
start_backups() {
    backup_tool "$1" ready || say "Warning: $(instance_dir "$1")/backup.json could not be written, so the Software page does not show backups"
    systemctl enable --now "$backup_unit$1.timer" >/dev/null 2>&1 ||
        say "Warning: could not start $backup_unit$1.timer; see: systemctl status $backup_unit$1.timer"
}
backup_instance() { # <instance>: the shared checks
    [[ -n $1 ]] || usage
    instance_exists "$1" || fail "no instance named $1" "create it first: $0 create $1 --role production --site <host>" NO_INSTANCE
}
# ================================================================ backup
backup() {
    local instance=${1:-} if_due=
    need_root backup "$@"
    backup_instance "$instance"; shift
    while (($#)); do
        case $1 in
            --if-due) if_due=1; shift ;;
            *) usage ;;
        esac
    done
    if [[ -z $(current_release "$instance") ]]; then
        [[ -n $if_due ]] && return 0
        fail "$instance has no release in service, so there is nothing to back up" "put one in service first: $0 release $instance <application archive> --tag <app-vX.Y.Z>" NO_RELEASE
    fi
    if [[ -n $if_due ]]; then
        backup_tool "$instance" take --if-due || exit 1
        return
    fi
    backup_tool "$instance" take || fail "$instance was not backed up" 'fix what is named above, then run the same command' BACKUP_FAILED
}
# ================================================================ restore
restore() {
    local instance=${1:-} wanted='' keep=''
    need_root restore "$@"
    backup_instance "$instance"; shift
    while (($#)); do
        case $1 in
            --without-safety-backup) keep=1; shift ;;
            -*) usage ;;
            *) [[ -z $wanted ]] || usage; wanted=$1; shift ;;
        esac
    done
    if [[ -z $wanted ]]; then
        backup_tool "$instance" list
        return
    fi
    local dir place
    dir=$(instance_dir "$instance")
    [[ -x $dir/current/bilibi-web ]] || fail "$instance has no release in service" "put one in service first: $0 release $instance <application archive> --tag <app-vX.Y.Z>" NO_RELEASE
    lock_release_policy "$instance"
    place=$(backup_tool "$instance" open "$wanted") || fail 'nothing was changed' '' BACKUP_INVALID
    say "$instance: every file in the backup $(basename "$place") is whole. $instance pauses from here."
    systemctl stop "$installer_path$instance.path" "$installer_unit$instance" "$unit_name$instance"
    if [[ -z $keep ]] && ! backup_tool "$instance" take --before-restore; then
        restore_stopped "$instance" "$instance could not be backed up as it is now" "to restore anyway, and keep the present database beside the restored one: sudo bilibi restore $instance $(basename "$place") --without-safety-backup"
    fi
    backup_tool "$instance" load "$place" || restore_stopped "$instance" 'the database could not be restored'
    # The release in service brings an older backup up to date before anyone uses it.
    local env_file=$dir/env.restore
    { with_env "$instance" "$dir/current/bilibi-web" migrate && with_env "$instance" "$dir/current/bilibi-web" seed-production; } >>"$log" 2>&1 ||
        restore_stopped "$instance" 'the restored database could not be updated for this release' "read $log, then run the same command"
    # shellcheck disable=SC2034 # with_env reads it
    env_file=
    backup_tool "$instance" files "$place" || restore_stopped "$instance" 'the files could not be put back'
    backup_tool "$instance" swap || restore_stopped "$instance" 'the restored database could not take its place'
    systemctl start "$unit_name$instance" || true # wait_healthy says whether it came up
    if ! wait_healthy "$instance"; then
        systemctl stop "$unit_name$instance"
        backup_tool "$instance" swap --back
        restore_stopped "$instance" 'the restored instance did not answer' "read journalctl -u $unit_name$instance"
    fi
    backup_tool "$instance" 'done' "$place" ${keep:+--keep-replaced}
    backup_tool "$instance" tidy
    start_installer "$instance"
    say "$instance: restored. It answers at $(env_value "$instance" APP_ORIGIN) with the records of $(basename "$place")."
}
# restore_stopped <instance> <why> [<next>]: the live database was not touched
# or is back, so the instance goes on as it was.
restore_stopped() {
    backup_tool "$1" tidy || true
    systemctl start "$unit_name$1" || true
    start_installer "$1"
    if wait_healthy "$1"; then
        fail "$2. $1 is back as it was" "${3:-fix what is named above, then run the same command}" RESTORE_FAILED
    fi
    fail "$2, and $1 does not answer" "read journalctl -u $unit_name$1" RESTORE_FAILED
}
