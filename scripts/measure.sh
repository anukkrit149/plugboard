#!/bin/bash
# Samples Plugboard resource use into a CSV. Records process metrics and file sizes
# only, never message data, phone numbers, or tokens.
#
# Usage: scripts/measure.sh <minutes> [output.csv]
# WA_MEASURE_INTERVAL overrides the 30-second sample interval.
set -euo pipefail

if [[ $# -lt 1 || ! "$1" =~ ^[0-9]+$ ]]; then
  echo "usage: $0 <minutes> [output.csv]" >&2
  exit 2
fi

minutes=$1
out=${2:-plugboard-measure-$(date +%Y%m%d-%H%M%S).csv}
interval=${WA_MEASURE_INTERVAL:-30}
root=${WA_MCP_HOME:-$HOME/Library/Application Support/plugboard.noindex}

file_kb() {
  local total=0 size path
  for path in "$@"; do
    if [[ -e "$path" ]]; then
      size=$(du -sk "$path" | awk '{print $1}')
      total=$((total + size))
    fi
  done
  echo "$total"
}

# Prints: footprint_kb rss_kb cpu_seconds open_files
sample_process() {
  local pid=$1 footprint rss cpu files
  footprint=$(footprint "$pid" 2>/dev/null \
    | awk '/phys_footprint:/ {v=$2; u=$3; if (u=="MB") v*=1024; if (u=="GB") v*=1048576; print int(v); exit}')
  rss=$(ps -o rss= -p "$pid" 2>/dev/null | tr -d ' ')
  cpu=$(ps -o cputime= -p "$pid" 2>/dev/null | awk -F'[:.]' '{
    if (NF==4) print $1*3600 + $2*60 + $3 + $4/100;
    else if (NF==3) print $1*60 + $2 + $3/100;
    else print $1 }')
  files=$(lsof -p "$pid" 2>/dev/null | awk 'END {print (NR > 0 ? NR - 1 : 0)}')
  echo "${footprint:-0} ${rss:-0} ${cpu:-0} ${files:-0}"
}

processes() {
  ps -axo pid=,command= | awk '
    $2 ~ /(^|\/)plugboard$/ && $3 == "daemon" { print $1, "daemon" }
    $2 ~ /(^|\/)plugboard$/ && $3 == "serve"  { print $1, "bridge" }'
}

echo "timestamp,role,pid,footprint_kb,rss_kb,cpu_seconds,open_files,app_db_kb,protocol_db_kb" > "$out"
end=$(( $(date +%s) + minutes * 60 ))

while :; do
  now=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  app_kb=$(file_kb "$root/app.db" "$root/app.db-wal" "$root/app.db-shm")
  protocol_kb=$(file_kb "$root/accounts")
  while read -r pid role; do
    [[ -n "${pid:-}" ]] || continue
    read -r footprint rss cpu files < <(sample_process "$pid")
    echo "$now,$role,$pid,$footprint,$rss,$cpu,$files,$app_kb,$protocol_kb" >> "$out"
  done < <(processes)
  [[ $(date +%s) -lt $end ]] || break
  sleep "$interval"
done

echo "Wrote $out"
awk -F, 'NR > 1 && $2 == "daemon" {
  if (!n++) { c0 = $6 } c1 = $6; if ($4 > peak) peak = $4; last = $4
} END {
  if (n) printf "Daemon: %d samples, last %.1f MB, peak %.1f MB, CPU used %.2f s\n", n, last/1024, peak/1024, c1-c0
  else print "No daemon samples. Is Plugboard running?"
}' "$out"
