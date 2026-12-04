#!/bin/sh
# Stands in for vfkit in tests. The "kernel" file names what to do. The environment is empty.
for arg in "$@"; do
    case "$arg" in
    virtio-serial,logFilePath=*) log="${arg#virtio-serial,logFilePath=}" ;;
    linux,kernel=*)
        kernel="${arg#linux,kernel=}"
        kernel="${kernel%%,*}"
        ;;
    esac
done
read -r mode <"$kernel"
case "$mode" in
args) printf '%s\n' "$@" >"$log" ;;
halt) echo "bye" >"$log" ;;
panic)
    echo "Kernel panic - not syncing: from the fake" >"$log"
    exec /bin/sleep 30
    ;;
fail)
    echo "boom from the fake" >&2
    exit 3
    ;;
run) exec /bin/sleep 30 ;;
esac
