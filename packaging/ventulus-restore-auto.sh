#!/bin/bash
# Give hwmon fans back and reset the GPU fan curves the daemon drove after it
# stops.
#
# This runs as ExecStopPost, so it runs after a clean stop and also after a
# crash, SIGKILL, an OOM kill or a panic: systemd.service(5) runs ExecStopPost=
# when the service "exited unexpectedly" as well.
#
# Defence in depth (DEC-502). Every stop the daemon itself handles -- SIGTERM,
# SIGINT, a watchdog timeout before its abort window runs out, a supervised task
# dying -- hands everything back in-process first. What is left for this script
# is an exit where no daemon code ran (SIGKILL, an OOM kill, an abort, a watchdog
# stop cut off by TimeoutAbortSec) or a write wedged in a driver that landed
# after the daemon's own hand-back. Replaying a record the daemon already
# honoured is harmless.
#
# DEC-382: hwmon headers are given back EXACTLY as the daemon found them. Before
# it switches a header to manual mode, the daemon adds it to a record in its
# runtime directory, and this script replays that record: each header gets its
# recorded pwmN_enable back (and its duty, if it was already in manual mode),
# confirmed by reading it back, with lm-sensors fancontrol's fallback —
# pwmN_enable=0 (full speed), else manual at 255 — where that fails. A switch the
# driver makes write-only (dell_smm's, DEC-398) cannot be read back, so there the
# write succeeding is the confirmation. A header the daemon never took is not
# touched. This replaces a loop that wrote
# pwm_enable=2 to EVERY header on the machine: 2 is automatic only on it87. It is
# Thermal Cruise on nct6775, and on an NZXT Kraken (nzxt-kraken3) it uploads a
# curve buffer that is all zero unless something wrote it — a 0% pump curve.
#
# The hand-back rules below restate daemon/src/hwmon/handback.rs, which is the
# canonical copy; daemon/tests/restore_auto_script.rs holds the two together.
#
# DEC-516: on an it87 chip whose manual duty and firmware curve share a register,
# a header's "mode 2" line is followed by a "curve-start" line naming its
# pwmN_auto_start. It is written only while that header reads automatic (2): in
# manual mode the same register is the live duty.
#
# DEC-414 (TS-aa): a second record, gpu-handback, in the same line format. The
# legacy (pre-RDNA3) GPU verify is the one path that puts an amdgpu fan in
# manual mode (pwm1_enable=1), and amdgpu is outside the hwmon ledger by design,
# so the verify records the card's original there before its write -- its mode,
# or "manual <raw>" with its duty when another tool had it in manual (DEC-447) --
# and drops the line once it has restored the fan. A line still present here is
# a verify that did not finish: its card gets its original back. A card no line
# names -- including one another tool put in manual mode -- is not touched.
#
# DEC-435 (DC-aa): a third record, gpu-pmfw-handback, for RDNA3+ cards driven
# through the PMFW fan_curve interface; see the loop at the end.
#
# DEC-512 (DRV-e): the out-of-tree nct6687d driver holds a fan-control lease
# (fan_control_watchdog in the hwmon folder) that the daemon renews while it
# holds a header there; when it runs out, the driver restores the headers itself.
# Once every hwmon-handback line in a folder has been given back, the lease is
# disarmed (0), so the driver does not later move a header found in manual mode
# to the BIOS curve. A folder with a line that could not be given back keeps its
# lease, and the driver restores what this script could not. The file is only
# written if it already exists and is writable, so nothing is ever created.
#
# DEC-199: an hwmon line names the real path under /sys/devices (DEC-518; a
# record written before that names a /sys/class/hwmon *symlink*), and a GPU line
# goes through a /sys/class one. Either way the service sandbox grants write
# access via ReadWritePaths=/sys/devices (the real backing path). A
# ReadWritePaths entry on the /sys/class/* symlink directories does NOT work —
# writes fail with EROFS.

# systemd sets RUNTIME_DIRECTORY for RuntimeDirectory=ventulus; a list is
# ':'-separated, and this unit has one entry. VENTULUS_SYSFS_ROOT exists only
# so the test suite can point this at a fake tree; the unit never sets it.
runtime_dir="${RUNTIME_DIRECTORY:-/run/ventulus}"

# LIFE-a (DEC-487): a daemon refused because another one is running -- one
# started by hand holds the lock or serves on the socket -- exits 75
# (single_instance::ANOTHER_INSTANCE_EXIT_CODE) before it writes anything here.
# The records in this directory are the running daemon's, so replaying them
# would hand back the headers it drives. systemd passes how the main process
# ended as EXIT_CODE and EXIT_STATUS (systemd.exec(5)).
if [ "${EXIT_CODE:-}" = exited ] && [ "${EXIT_STATUS:-}" = 75 ]; then
    exit 0
fi

# DEC-502: the records belong to whichever daemon holds handback.lock in this
# directory. It takes the lock before it writes its first record and releases
# it once its own hand-back at the stop has run; the kernel releases it however
# else it ends, SIGKILL included. So a lock someone else still holds means a
# daemon is running and drives what the records name -- a daemon started by hand
# while this unit's start failed before its single-instance lock (a broken
# config exits 1, not 75) -- and replaying them would hand its hardware back
# underneath it. Held on fd 9 for the rest of this script -- keep it in this
# shell, not a subshell -- so a daemon starting meanwhile keeps no records
# rather than having them replayed and removed. No lock file (a
# daemon older than DEC-502), no flock(1), or an error other than a conflict:
# replay, as before.
records_lock="${runtime_dir%%:*}/handback.lock"
if [ -e "$records_lock" ] && command -v flock >/dev/null 2>&1 \
    && exec 9<"$records_lock"; then
    flock -n -E 75 9
    if [ $? = 75 ]; then
        echo "ventulus-restore-auto: a running ventulusd holds $records_lock;" \
            "its hand-back records are left to it" >&2
        exit 0
    fi
fi

records=("${runtime_dir%%:*}/hwmon-handback" "${runtime_dir%%:*}/gpu-handback")
sysfs_root="${VENTULUS_SYSFS_ROOT:-/sys}"
# DEC-512: hwmon folders whose hwmon-handback lines were all given back, and
# those with one that was not.
declare -A lease_given_back=() lease_kept=()

# The value of a sysfs attribute, whitespace stripped; fails if unreadable.
read_value() {
    local v
    v=$(cat "$1" 2>/dev/null) || return 1
    printf '%s' "${v//[[:space:]]/}"
}

# fancontrol's pwmdisable: no fan control (full speed), else manual at 255.
# 190 is fancontrol's own threshold — some chips cap the register below 255.
full_speed() {
    local enable=$1 pwm=$2 duty
    if echo 0 > "$enable" 2>/dev/null && [ "$(read_value "$enable")" = 0 ]; then
        return 0
    fi
    if echo 1 > "$enable" 2>/dev/null && echo 255 > "$pwm" 2>/dev/null; then
        duty=$(read_value "$pwm") && [ "$duty" -ge 190 ] 2>/dev/null && return 0
    fi
    return 1
}

# Give one header back; 0 = restored or at full speed, 1 = nothing could be written.
hand_back() {
    local enable=$1 pwm=$2 kind=$3 value=$4 mode
    case "$kind" in
        mode)
            if echo "$value" > "$enable" 2>/dev/null \
                && [ "$(read_value "$enable")" = "$value" ]; then
                return 0
            fi
            ;;
        write-only)
            # Nothing can read this switch back, so the write succeeding is the
            # only confirmation there is. Falling back after it would take back
            # the mode just given: the fallback's 1 is manual mode on dell_smm.
            if echo "$value" > "$enable" 2>/dev/null; then
                return 0
            fi
            ;;
        manual)
            if echo 1 > "$enable" 2>/dev/null && echo "$value" > "$pwm" 2>/dev/null; then
                mode=$(read_value "$enable")
                # Some drivers report mode 0 for manual at full scale (DEC-326).
                if [ "$mode" = 1 ] || { [ "$mode" = 0 ] && [ "$value" -ge 254 ] \
                    && [ "$(read_value "$pwm")" -ge 254 ] 2>/dev/null; }; then
                    return 0
                fi
            fi
            ;;
    esac
    full_speed "$enable" "$pwm"
}

for record in "${records[@]}"; do
    [ -r "$record" ] || continue
    while IFS=$'\t' read -r enable pwm kind value; do
        case "$enable" in '' | '#'*) continue ;; esac
        # The record is root's, in a root-owned directory, but a line is still
        # checked before anything is written to the path it names: both paths
        # under the sysfs root, the enable file belonging to that very pwm file.
        case "$pwm" in "$sysfs_root"/*) ;; *) continue ;; esac
        [[ "$pwm" =~ /pwm[0-9]+$ ]] || continue
        if [ "$kind" = curve-start ]; then
            # DEC-516: this line names pwmN_auto_start, not pwmN_enable.
            [ "$enable" = "${pwm}_auto_start" ] && [ -e "$enable" ] || continue
            [[ "$value" =~ ^[0-9]{1,3}$ ]] && [ "$value" -le 255 ] || continue
            [ "$(read_value "${pwm}_enable")" = 2 ] || continue
            if ! echo "$value" > "$enable" 2>/dev/null \
                || [ "$(read_value "$enable")" != "$value" ]; then
                echo "ventulus-restore-auto: could not restore $enable" >&2
            fi
            continue
        fi
        [ "$enable" = "${pwm}_enable" ] || continue
        case "$kind" in
            mode | write-only | manual)
                # Anything but a small integer is unrecorded: fall back.
                [[ "$value" =~ ^[0-9]{1,3}$ ]] && [ "$value" -le 255 ] || kind=full
                ;;
            full) ;;
            *) continue ;;
        esac
        if [ ! -e "$enable" ]; then
            # DEC-518: its driver is not loaded, or its device is unplugged.
            echo "ventulus-restore-auto: $enable is not there, so that fan" \
                "cannot be given back" >&2
            continue
        fi
        folder=${pwm%/*}
        if hand_back "$enable" "$pwm" "$kind" "$value"; then
            [ "$record" = "${records[0]}" ] && lease_given_back["$folder"]=1
        else
            echo "ventulus-restore-auto: could not give $enable back" >&2
            [ "$record" = "${records[0]}" ] && lease_kept["$folder"]=1
        fi
    done < "$record"
    # Consumed, as systemd used to consume it by emptying this directory: the
    # unit keeps the directory now (RuntimeDirectoryPreserve=yes), and a record
    # left here would be replayed again by a later start that fails before its
    # daemon writes its own -- over whatever has the headers by then.
    rm -f -- "$record"
done

# DEC-512: disarm the nct6687d lease of each folder given back whole.
for folder in "${!lease_given_back[@]}"; do
    [ -n "${lease_kept[$folder]:-}" ] && continue
    case "$folder" in *..*) continue ;; esac
    lease="$folder/fan_control_watchdog"
    if [ -f "$lease" ] && [ -w "$lease" ]; then
        echo 0 > "$lease" 2>/dev/null \
            || echo "ventulus-restore-auto: could not disarm $lease" >&2
    fi
done

# DEC-435 (DC-aa): a GPU fan curve is reset only on a card the daemon drove.
# Before its first PMFW fan_curve write to a card -- a profile's curve or a
# hardware verify -- the daemon names the card in gpu-pmfw-handback, and drops
# it once it has put the card back on firmware auto itself (POST
# /gpu/{id}/fan/reset). Each line is "<fan_curve>\t<fan_zero_rpm_enable or ->";
# its card gets the curve reset ("r", then "c") and firmware zero-RPM idle
# fan-stop back ("1", then "c"), which the daemon turns off before it writes a
# curve. A card no line names -- one LACT or CoreCtrl manages -- is not touched.
# This used to reset every card on the machine, replacing such a tool's curve on
# every stop and restart.
pmfw_record="${runtime_dir%%:*}/gpu-pmfw-handback"
if [ -r "$pmfw_record" ]; then
    while IFS=$'\t' read -r fan_curve zero_rpm; do
        case "$fan_curve" in '' | '#'*) continue ;; esac
        # Checked before anything is written, as a hwmon line is: a PMFW
        # fan_curve under the sysfs root, and a zero-RPM file only if it is that
        # card's own.
        case "$fan_curve" in
            *..*) continue ;;
            "$sysfs_root"/*/gpu_od/fan_ctrl/fan_curve) ;;
            *) continue ;;
        esac
        if [ -w "$fan_curve" ]; then
            { echo r > "$fan_curve" && echo c > "$fan_curve"; } 2>/dev/null \
                || echo "ventulus-restore-auto: could not reset $fan_curve" >&2
        fi
        # Re-enabled even when the curve reset failed, as the daemon does: left
        # off, a fan that stopped at idle would run continuously.
        if [ "$zero_rpm" = "${fan_curve%/fan_curve}/fan_zero_rpm_enable" ] && [ -w "$zero_rpm" ]; then
            { echo 1 > "$zero_rpm" && echo c > "$zero_rpm"; } 2>/dev/null \
                || echo "ventulus-restore-auto: could not re-enable $zero_rpm" >&2
        fi
    done < "$pmfw_record"
    rm -f -- "$pmfw_record" # consumed, as the hwmon records are above
fi

# ExecStopPost's status is not a verdict on the fans — each failure is reported
# above — and a non-zero exit here would only mark the unit failed after a clean
# stop.
exit 0
