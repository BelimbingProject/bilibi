#!/usr/bin/env bash
# Disposable proof of backup and restore: loses a record, an uploaded file and
# the settings key, restores the last good backup, and compares all three.
# Run it only in a lab; it changes the production instance there.
set -euo pipefail
[[ $(cat /run/systemd/container) =~ ^(systemd-nspawn|podman|docker)$ ]]
dir=/opt/bilibi/production
owner=$(stat -c %U "$dir/data")
sql() { runuser -u postgres -- psql -d bilibi_production -XAtq -v ON_ERROR_STOP=1 -c "$1"; }
seen() { # the record, the file and the keys, as one line each
    sql "SELECT 'record: ' || note FROM backup_proof"
    printf 'file: %s\n' "$(runuser -u "$owner" -- cat "$dir/data/media/backup-proof.txt")"
    printf 'keys: %s\n' "$(grep _KEY= "$dir/env" | sort | sha256sum)"
}
finish() { sql 'DROP TABLE IF EXISTS backup_proof'; rm -f "$dir/data/media/backup-proof.txt"; }

sql 'DROP TABLE IF EXISTS backup_proof; CREATE TABLE backup_proof (note text); ALTER TABLE backup_proof OWNER TO bilibi_production'
sql "INSERT INTO backup_proof VALUES ('entered before the backup')"
runuser -u "$owner" -- sh -c "mkdir -p '$dir/data/media' && echo 'uploaded before the backup' > '$dir/data/media/backup-proof.txt'"
before=$(seen)
bilibi backup production

echo '== Lose the record, the file and the settings key'
sql "UPDATE backup_proof SET note = 'lost'"
rm "$dir/data/media/backup-proof.txt"
sed -i 's/^BILIBI_SETTINGS_KEY=.*/BILIBI_SETTINGS_KEY=lost/' "$dir/env"

bilibi restore production latest
after=$(seen)
diff <(echo "$before") <(echo "$after")
systemctl is-active --quiet bilibi@production
systemctl is-active --quiet bilibi-backup@production.timer
finish
echo 'PASS: the record, the file and the keys are back, and Bilibi answers.'
