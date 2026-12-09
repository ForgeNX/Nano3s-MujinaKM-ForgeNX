#!/bin/bash
# Host reproduction of the ipc6.log cap. Needs gcc, rustc, python3, strace.
# Builds the real module (mujina-miner/src/board/nano3s_log_rotate.rs) into
# a small driver and runs it against a stand-in for the sharefs daemon's
# O_APPEND descriptor. Prints PASS/FAIL per check, exits non-zero on FAIL.
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
W="${WORKDIR:-$(mktemp -d)}"
mkdir -p "$W"
fail=0
check() { if eval "$2"; then echo "PASS  $1"; else echo "FAIL  $1"; fail=1; fi; }

gcc -O2 -o "$W/writer" "$HERE/writer.c" || exit 1
gcc -O2 -o "$W/old_rotate" "$HERE/old_rotate.c" || exit 1
gcc -shared -fPIC -o "$W/shim_ebusy.so" "$HERE/shim_ebusy.c" || exit 1
rustc -O --edition 2024 -o "$W/rotate_main" "$HERE/rotate_main.rs" 2>"$W/rustc.log" || { cat "$W/rustc.log"; exit 1; }

CAP=1048576   # ROTATE_AT_BYTES
KEEP=65536    # KEEP_TAIL_BYTES
LOG="$W/ipc6.log"

# Starts the writer, rotates every 20 ms while it runs, then checks the log.
# $1 = label, $2.. = extra command prefix for the rotate call, WRITER_FLAGS env
run_scenario() {
    local label="$1"; shift
    rm -f "$LOG" "$LOG.rot"
    # Pre-existing oversized log like the device's (2.3 MB, over the cap).
    python3 - "$LOG" <<'PY'
import sys
with open(sys.argv[1], "wb") as f:
    for i in range(35000):
        f.write(b"old history line %08d ........................................\n" % i)
PY
    local pre; pre=$(stat -c %s "$LOG"); local ino0; ino0=$(stat -c %i "$LOG")
    "$W/writer" "$LOG" 150000 ${WRITER_FLAGS:-} > "$W/writer.out" &
    local wpid=$!
    local rotations=0 maxsize=0
    while kill -0 $wpid 2>/dev/null; do
        out=$("$@" "$W/rotate_main" "$LOG" $CAP $KEEP 2>&1)
        case "$out" in rotated*) rotations=$((rotations+1));; *error*) echo "$label: $out"; fail=1;; esac
        s=$(stat -c %s "$LOG"); [ "$s" -gt "$maxsize" ] && maxsize=$s
        sleep 0.02
    done
    wait $wpid
    local last; last=$(sed -n 's/.*last seq \([0-9]*\).*/\1/p' "$W/writer.out")
    echo "--- $label: pre-size=$pre rotations=$rotations max-size-seen=$maxsize final-size=$(stat -c %s "$LOG")"
    SCEN_ROT=$rotations; SCEN_MAX=$maxsize; SCEN_INO_SAME=$([ "$ino0" = "$(stat -c %i "$LOG")" ] && echo 1 || echo 0)
    python3 "$HERE/check_log.py" "$LOG" "$last"; SCEN_CHECK=$?
}

echo "== A: O_APPEND writer, rotation in place"
WRITER_FLAGS="" run_scenario "A" env
check "A rotated at least twice while the writer ran" '[ $SCEN_ROT -ge 2 ]'
check "A same inode before and after (file never replaced)" '[ $SCEN_INO_SAME = 1 ]'
check "A size never far above the cap (max seen < cap + 512 KiB)" '[ $SCEN_MAX -lt $((CAP + 524288)) ]'
check "A no NUL bytes, no torn lines, writer reached the end of the same file" '[ $SCEN_CHECK = 0 ]'
check "A no leftover files next to the log" '[ "$(ls "$W" | grep -c "^ipc6.log")" = 1 ]'

echo "== A1: single rotation of a 2.3 MB log: size drops, exactly one rotated line"
rm -f "$LOG"
python3 - "$LOG" <<'PY'
import sys
with open(sys.argv[1], "wb") as f:
    for i in range(35000):
        f.write(b"old history line %08d ........................................\n" % i)
PY
before=$(stat -c %s "$LOG")
"$W/rotate_main" "$LOG" $CAP $KEEP
after=$(stat -c %s "$LOG")
echo "before=$before after=$after rotated-lines=$(grep -c 'ipc6.log rotated' "$LOG")"
check "A1 size below the cap and near the kept tail" '[ $after -lt $((KEEP + 512)) ]'
check "A1 exactly one rotated line" '[ "$(grep -c "ipc6.log rotated" "$LOG")" = 1 ]'
check "A1 a second call right after does nothing" '[ "$("$W/rotate_main" "$LOG" $CAP $KEEP)" = "nothing to do" ]'

echo "== B: rename forced to fail with EBUSY (LD_PRELOAD)"
rm -f "$LOG" "$LOG.rot"
python3 -c "open('$LOG','wb').write(b'x'*2400000)"
old=$(LD_PRELOAD="$W/shim_ebusy.so" "$W/old_rotate" "$LOG" "$LOG.rot")
echo "$old"
check "B the .14 style rename rotation fails with EBUSY under the shim" 'echo "$old" | grep -q "errno=16"'
rm -f "$LOG.rot"
WRITER_FLAGS="" LD_PRELOAD="$W/shim_ebusy.so" run_scenario "B" env LD_PRELOAD="$W/shim_ebusy.so"
check "B new code still rotates with rename broken" '[ $SCEN_ROT -ge 2 ]'
check "B log intact after rotations" '[ $SCEN_CHECK = 0 ]'
strace -f -qq -e trace=rename,renameat,renameat2,unlink,unlinkat,ftruncate,openat -o "$W/strace.out" \
    "$W/rotate_main" "$LOG" 1 $KEEP >/dev/null 2>&1
echo "syscalls on the log path during one rotation:"; grep -E "ipc6.log|ftruncate|rename|unlink" "$W/strace.out" | grep -v ENOENT | cut -c1-150
check "B the rotation makes no rename or unlink call" '! grep -E "rename|unlink" "$W/strace.out" | grep -q .'
check "B it truncates through ftruncate on the log's own descriptor" 'grep -q "^[0-9 ]*ftruncate(" "$W/strace.out"'

echo "== C: negative control, writer WITHOUT O_APPEND"
WRITER_FLAGS="--no-append" run_scenario "C" env
check "C a non-append writer leaves NUL bytes (why O_APPEND on the daemon matters)" '[ $SCEN_CHECK != 0 ]'

echo
[ $fail = 0 ] && echo "ALL PASS" || echo "SOME CHECKS FAILED"
exit $fail
