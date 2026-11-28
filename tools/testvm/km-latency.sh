#!/usr/bin/env bash
# Runs km-latency.py's measurements on the test VMs for each nioxd
# scheduling variant and CPU load, and prints a table of percentiles.
# niox-host and niox-client-a must be running, paired, with nioxd deployed
# (tools/dev/deploy.sh) and stress-ng installed. Each variant is applied as
# a drop-in (/etc/systemd/system/nioxd.service.d/latency.conf) on both VMs,
# which is removed at the end. Load is `stress-ng --cpu $(nproc)` on the
# machine(s) named; the probe tools run under SCHED_FIFO so that only
# nioxd (and the kernel) are measured.
#
#   tools/testvm/km-latency.sh [frames per run] [variant...]
#
# Variants: stock, nice (Nice=-10), fifo (CPUSchedulingPolicy=fifo,
# CPUSchedulingPriority=10, RestrictRealtime=no).
set -euo pipefail

count=${1:-2000}
shift || true
variants=(stock nice fifo)
[[ $# -gt 0 ]] && variants=("$@")
here=$(cd "$(dirname "$0")" && pwd)
host=192.168.122.201
client=192.168.122.202
key=$HOME/.ssh/niox_testvm
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT

on() {
    local ip=$1
    shift
    ssh -i "$key" -o LogLevel=ERROR "dev@$ip" "$@"
}

dropin() {
    case $1 in
    stock) echo "" ;;
    nice) printf '[Service]\nNice=-10\n' ;;
    fifo) printf '[Service]\nCPUSchedulingPolicy=fifo\nCPUSchedulingPriority=10\nRestrictRealtime=no\n' ;;
    esac
}

apply() {
    for ip in $host $client; do
        dropin "$1" | on $ip 'sudo sh -c "mkdir -p /etc/systemd/system/nioxd.service.d &&
            cat >/etc/systemd/system/nioxd.service.d/latency.conf &&
            systemctl daemon-reload && systemctl restart nioxd"'
    done
    for _ in $(seq 50); do
        on $host nioxctl status | grep -q 'client-a.*in focus cycle' && break
        sleep 0.2
    done
    on $host 'ps -o cls,ni,rtprio,comm -p $(pidof nioxd) | tail -1' | sed "s/^/  host nioxd: /" >&2
}

load() {
    for ip in $host $client; do on $ip 'sudo pkill stress-ng || true'; done
    case $1 in
    host) on $host 'nohup stress-ng --cpu $(nproc) -q >/dev/null 2>&1 &' ;;
    client) on $client 'nohup stress-ng --cpu $(nproc) -q >/dev/null 2>&1 &' ;;
    both) for ip in $host $client; do on $ip 'nohup stress-ng --cpu $(nproc) -q >/dev/null 2>&1 &'; done ;;
    esac
    sleep 2
}

local_run() {
    on $host "cd; (sudo python3 -I km-latency.py listen --count $count >recv.log 2>/dev/null &)
        sleep 0.5; sudo chrt -f 50 python3 -I km-latency.py inject --count $count >send.log; sleep 1
        sudo pkill -f '^python3 -I km-latency.py listen' || true
        python3 -I km-latency.py report send.log recv.log" | tail -1
}

remote_run() {
    on $client "cd; sudo pkill -f '^python3 -I km-latency.py' || true
        sudo firewall-cmd -q --add-port=4778/udp 2>/dev/null || true
        (sudo chrt -f 50 python3 -I km-latency.py echo >/dev/null 2>&1 &)
        (sudo python3 -I km-latency.py listen --count $count >recv.log 2>/dev/null &)"
    on $host "cd; nioxctl focus client-a >/dev/null
        sudo chrt -f 50 python3 -I km-latency.py offset $client >offset.log
        sudo chrt -f 50 python3 -I km-latency.py inject --count $count >send.log
        sudo chrt -f 50 python3 -I km-latency.py offset $client >>offset.log
        nioxctl focus host >/dev/null"
    sleep 1
    on $client "cd; sudo pkill -f '^python3 -I km-latency.py' || true; cat recv.log" >"$out/recv.log"
    on $host 'cat send.log' >"$out/send.log"
    on $host 'cat offset.log' >"$out/offset.log"
    python3 -I "$here/km-latency.py" report "$out/send.log" "$out/recv.log" --offset "$out/offset.log" | tail -1
}

for ip in $host $client; do scp -q -i "$key" "$here/km-latency.py" "dev@$ip:"; done
for v in "${variants[@]}"; do
    echo "== $v" >&2
    apply "$v"
    for l in none host; do
        load $l
        printf '%-6s local   load=%-6s %s\n' "$v" "$l" "$(local_run)"
    done
    for l in none host client both; do
        load $l
        printf '%-6s remote  load=%-6s %s\n' "$v" "$l" "$(remote_run)"
    done
    load none
done
for ip in $host $client; do
    on $ip 'sudo rm -rf /etc/systemd/system/nioxd.service.d/latency.conf &&
        sudo systemctl daemon-reload && sudo systemctl restart nioxd'
done
