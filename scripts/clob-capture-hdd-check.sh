#!/bin/sh
# Read-only host check for the CLOB capture disk.
# This script does not create directories and does not create .pommarket_hdd_mounted.
set -eu

uuid="${CLOB_CAPTURE_DISK_UUID:-2074496e-f50e-431a-a74d-1abe609ee656}"
mount="${CLOB_CAPTURE_HOST_MOUNT:-/mnt/pommarket-clob}"
# Optional. When unset, only UUID + mount point are validated (fstab should use UUID=2074496e-…).
source_dev="${CLOB_CAPTURE_DISK_SOURCE:-}"
data="${mount}/market_capture"
marker="${data}/.pommarket_hdd_mounted"

if ! command -v findmnt >/dev/null 2>&1; then
  echo "findmnt is required" >&2
  exit 1
fi

line="$(findmnt -n -o UUID,FSTYPE,SOURCE,TARGET --target "$mount" || true)"
if [ -z "$line" ]; then
  echo "mount is not available: $mount" >&2
  exit 1
fi

set -- $line
seen_uuid="$1"
fstype="$2"
source="$3"
target="$4"

if [ "$seen_uuid" != "$uuid" ]; then
  echo "uuid is $seen_uuid, expected $uuid" >&2
  exit 1
fi
if [ "$fstype" != "ext4" ]; then
  echo "filesystem is $fstype, expected ext4" >&2
  exit 1
fi
if [ -n "$source_dev" ] && [ "$source" != "$source_dev" ]; then
  echo "source is $source, expected $source_dev" >&2
  exit 1
fi
if [ "$target" != "$mount" ]; then
  echo "target is $target, expected $mount" >&2
  exit 1
fi
if [ ! -d "$data" ]; then
  echo "capture directory is unavailable: $data" >&2
  exit 1
fi
if [ ! -f "$marker" ]; then
  echo "host marker is missing: $marker" >&2
  exit 1
fi
if [ ! -r "$marker" ]; then
  echo "host marker is not readable: $marker" >&2
  exit 1
fi

data_line="$(findmnt -n -o UUID,SOURCE,TARGET --target "$data" || true)"
if [ -z "$data_line" ]; then
  echo "capture directory is not on a mounted filesystem: $data" >&2
  exit 1
fi
set -- $data_line
if [ "$1" != "$uuid" ] || [ "$3" != "$mount" ]; then
  echo "capture directory is not on $uuid at $mount" >&2
  exit 1
fi
if [ -n "$source_dev" ] && [ "$2" != "$source_dev" ]; then
  echo "capture directory source is $2, expected $source_dev" >&2
  exit 1
fi

uid=$(stat -c %u "$data")
gid=$(stat -c %g "$data")
mode=$(stat -c %a "$data")
perm=$(printf '%s' "$mode" | tail -c 3)
owner_bit=$(printf '%s' "$perm" | cut -c 1)
group_bit=$(printf '%s' "$perm" | cut -c 2)
other_bit=$(printf '%s' "$perm" | cut -c 3)
writable=0
case $owner_bit in 2|3|6|7) [ "$uid" = 65534 ] && writable=1 ;; esac
case $group_bit in 2|3|6|7) [ "$gid" = 65534 ] && writable=1 ;; esac
case $other_bit in 2|3|6|7) writable=1 ;; esac
if [ "$writable" != 1 ]; then
  echo "capture directory is not writable by uid 65534: $data mode=$mode owner=$uid:$gid" >&2
  exit 1
fi

echo "capture hdd ok uuid=$seen_uuid fstype=$fstype source=$source"
