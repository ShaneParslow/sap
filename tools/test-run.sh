#!/usr/bin/env bash
# Build one configuration, snapshot its kernel image, and boot it under
# QEMU with a watchdog. Long runs (the audit at interval 1 takes tens of
# minutes) go on while the tree changes: the run boots the snapshot, not
# target/, so rebuilding other configurations doesn't disturb it.
#
#   tools/test-run.sh <label> [--cheri] [cargo build arguments...]
#   tools/test-run.sh <label> --again
#
# Environment variables reach the build as usual, for example
#   SAP_ROOT=test-kernel SAP_AUDIT_INTERVAL=1 \
#     tools/test-run.sh audit1 --profile audit --features audit
#
# Everything about the run is in target/runs/<label>/: the image, `info`
# (commit, a hash of the uncommitted diff, the environment, the emulator),
# and `log`. `--again` boots that image again without building, so a run
# can be repeated after the tree has moved on.
#
# Start long runs as a tracked background task, not with `&` inside
# another command: a child started with `&` may die with its command.
#
# The watchdog ends the run early, so a hung run wastes minutes, not hours:
# - idle: QEMU used under 5% of a CPU for SAP_IDLE seconds (default 30). A
#   deadlocked kernel waits in `wfi`, which costs QEMU almost nothing; the
#   tests themselves never idle that long.
# - silent: no new output for SAP_SILENCE seconds (default 900), which
#   catches a kernel spinning without progress.
# - limit: SAP_LIMIT seconds in all (default 7200).
#
# The machine is that of tools/qemu.sh, which SAP_QEMU_MEMORY and SAP_QEMU_CPUS are for,
# with an empty disk.
#
# A test that can't find the device it is for says `missing device: ...` and goes on, as
# machines differ. This one has them all, so that counts as a failure here, unless
# SAP_MISSING_DEVICES=1.
#
# The last line says how it ended: PASS, FAIL, MISSING (a device), IDLE, SILENT or LIMIT,
# with the time taken. The exit status is 0 only for PASS.
set -euo pipefail

# The whole script is one function, read before it runs, so editing the
# file during a long run can't change what the run does.
main() {
  if [ $# -lt 1 ]; then
    echo "usage: $0 <label> [--cheri] [cargo build arguments...] | <label> --again" >&2
    exit 2
  fi
  label=$1
  shift

  here=$(cd "$(dirname "$0")" && pwd)
  root=$(dirname "$here")
  run="$root/target/runs/$label"
  again=0
  cheri=0
  args=()
  for arg in "$@"; do
    case "$arg" in
      --again) again=1 ;;
      --cheri) cheri=1 ;;
      *) args+=("$arg") ;;
    esac
  done
  if [ "$cheri" = 1 ]; then
    args+=(--features cheri)
  fi

  idle_limit=${SAP_IDLE:-30}
  silence_limit=${SAP_SILENCE:-900}
  total_limit=${SAP_LIMIT:-7200}

  if [ "$again" = 1 ]; then
    if [ ! -f "$run/sap-kernel" ]; then
      echo "no image to run again in $run" >&2
      exit 2
    fi
    grep -q '^emulator: cheri' "$run/info" && cheri=1
  else
    # Build, and find the image cargo produced.
    image=$(
      cargo build --manifest-path "$root/kernel/Cargo.toml" --message-format=json "${args[@]}" |
        sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | tail -n 1
    )
    if [ -z "$image" ]; then
      echo "build failed: no kernel image" >&2
      exit 2
    fi

    # Snapshot the image and what it was built from.
    rm -rf "$run"
    mkdir -p "$run"
    cp "$image" "$run/sap-kernel"
    {
      echo "label: $label"
      echo "commit: $(git -C "$root" rev-parse --short HEAD)"
      echo "diff: $(git -C "$root" diff HEAD | sha256sum | cut -c1-12)"
      echo "cargo: ${args[*]}"
      if [ "$cheri" = 1 ]; then echo "emulator: cheri"; else echo "emulator: qemu"; fi
      env | grep '^SAP_' | sort || true
    } >"$run/info"
  fi

  # An empty disk of its own for each run. The script becomes QEMU (`exec`), so
  # `pid` is QEMU's.
  rm -f "$run/disk.img"
  qemu=("$root/tools/qemu.sh")
  if [ "$cheri" = 1 ]; then
    qemu+=(--cheri)
  fi
  start=$(date +%s)
  SAP_DISK="$run/disk.img" "${qemu[@]}" "$run/sap-kernel" </dev/null >"$run/log" 2>&1 &
  pid=$!

  # CPU ticks QEMU has used so far.
  ticks() {
    awk '{ print $14 + $15 }' "/proc/$pid/stat" 2>/dev/null || echo 0
  }

  hz=$(getconf CLK_TCK)
  verdict=""
  idle_for=0
  last_size=0
  last_output=$start
  last_ticks=$(ticks)
  seconds=0
  while kill -0 "$pid" 2>/dev/null; do
    # Poll every second, so the time reported is close; check every five.
    sleep 1
    seconds=$((seconds + 1))
    if [ $((seconds % 5)) != 0 ]; then
      continue
    fi
    now=$(date +%s)

    size=$(stat -c %s "$run/log")
    if [ "$size" != "$last_size" ]; then
      last_size=$size
      last_output=$now
    fi

    # Under 5% of a CPU over these 5 seconds counts as idle.
    current=$(ticks)
    if [ $(((current - last_ticks) * 100)) -lt $((hz * 5 * 5)) ]; then
      idle_for=$((idle_for + 5))
    else
      idle_for=0
    fi
    last_ticks=$current

    if [ "$idle_for" -ge "$idle_limit" ]; then
      verdict=IDLE
    elif [ $((now - last_output)) -ge "$silence_limit" ]; then
      verdict=SILENT
    elif [ $((now - start)) -ge "$total_limit" ]; then
      verdict=LIMIT
    fi
    if [ -n "$verdict" ]; then
      kill "$pid" 2>/dev/null || true
      break
    fi
  done

  status=0
  wait "$pid" || status=$?
  if [ -z "$verdict" ]; then
    # QEMU's status isn't enough: now and then it is 0 when the kernel halted
    # with a failure.
    if [ "$status" = 0 ] && grep -aq "halted by user (success)" "$run/log"; then
      verdict=PASS
    else
      verdict=FAIL
    fi
  fi

  elapsed=$(($(date +%s) - start))
  tail -n 5 "$run/log"
  if [ "$verdict" = PASS ] && [ "${SAP_MISSING_DEVICES:-0}" != 1 ] &&
    grep -a "missing device: " "$run/log"; then
    verdict=MISSING
  fi
  echo "$verdict $label after ${elapsed}s (log: $run/log)"
  [ "$verdict" = PASS ]
}

main "$@"; exit
