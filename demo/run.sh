#!/usr/bin/env bash
# demo/run.sh: the Tally demo, end to end, in about two and a half minutes (as root).
# Run demo/setup.sh first. Keep the dashboard open next to it: http://localhost:7070
#
#   1. start five sleeping machines
#   2. send requests to web through its host: its bar on the dashboard moves
#   3. stop: Tally puts web to sleep once it has been idle long enough
#   4. one more request: the host wakes web; the wake time is printed
#   5. the invoice
#   6. exact bytes: 10 MB from app-1 to app-2, Tally against the kernel's counters
set -u
VX_DIR=${VX_DIR:-/home/ankit/virtax}
export VIRTAX_API=${VIRTAX_API:-172.22.61.39}
HOST=${HOST:-web.172-22-61-39.sslip.io}
REQUESTS=${REQUESTS:-300}
# Requests go from Windows, as from outside: virtax's ingress refuses connections
# from the node to its own address. On a node with a separate client, set CURL=curl.
CURL=${CURL:-/mnt/c/Windows/System32/curl.exe}; NULL=NUL; [ "$CURL" = curl ] && NULL=/dev/null
cd "$VX_DIR"
export VIRTAX_API_KEY="$(cat .virtax-state/api-key)"
B=$'\033[1m'; G=$'\033[32m'; R=$'\033[31m'; N=$'\033[0m'
say() { printf '\n%s== %s%s\n' "$B" "$*" "$N"; }
LIST=$(mktemp); trap 'rm -f $LIST' EXIT
refresh() { ./vx machine list --json > $LIST; }
id_of() { python3 -I -c "import json;m=[x for x in json.load(open('$LIST'))['machines'] if x['name']=='$1'];print(m[0]['id'] if m else '')"; }
phase() { ./vx machine list --json | python3 -I -c "import sys,json;m=[x for x in json.load(sys.stdin)['machines'] if x['id']=='$1'];print(m[0]['phase'] if m else '')"; }
ip_of() { python3 -I -c "import json;m=[m for m in json.load(open('$LIST'))['machines'] if m['id']=='$1'][0];print([d for d in m['shape']['devices'] if d['kind']=='net'][0]['address'])"; }
row() { python3 -I -c "import json;m=[m for m in json.load(open('/run/tally/stats.json'))['machines'] if m['machine_id']=='$1'];m=m[0] if m else {};print(m.get('$2',0))"; }
tapof() { python3 -I -c "import json;print(json.load(open('/var/lib/virtax/worker/held.json'))['$1']['taps'][0])"; }
now() { date +%s.%N; }
secs() { python3 -I -c "print(f'{$2 - $1:.2f}')"; }
human() { numfmt --to=iec --suffix=B "$1" 2>/dev/null || echo "$1 B"; }
START=$(now)
refresh
IDLE=$(grep -E '^idle_after_secs' /etc/tally/tally.toml 2>/dev/null | tr -dc 0-9); IDLE=${IDLE:-60}

say "1. Start five machines"
for n in web app-1 app-2 app-3 app-4; do
  M=$(id_of $n); t0=$(now)
  case $(phase $M) in
    hibernated) ./vx machine wake $M --wait >/dev/null 2>&1; how="woke" ;;
    stopped) ./vx machine start $M >/dev/null 2>&1; ./vx machine wait $M running >/dev/null 2>&1; how="started" ;;
    *) how="was already" ;;
  esac
  printf '  %-6s %s %-8s %5s s\n' "$n" "$how" "$(phase $M)" "$(secs $t0 $(now))"
done
sleep 2
echo "  Tally is metering them all: open http://localhost:7070"

say "2. $REQUESTS requests to web through https://$HOST"
W=$(id_of web)
s0=$(row $W sent_bytes); r0=$(row $W recv_bytes); t0=$(now)
urls=(); for i in $(seq $REQUESTS); do urls+=(-o $NULL "https://$HOST/?n=$i"); done
ok=$($CURL -sk --resolve $HOST:443:$VIRTAX_API -w '%{http_code}\n' "${urls[@]}" | grep -c '^200')
sleep 2
echo "  $ok of $REQUESTS answered 200 in $(secs $t0 $(now)) s"
echo "  Tally: web sent $(human $(( $(row $W sent_bytes) - s0 ))), received $(human $(( $(row $W recv_bytes) - r0 ))). Watch its bar on the dashboard."

say "3. Stop. Tally puts web to sleep after $IDLE s with no traffic"
t0=$(now)
while :; do
  p=$(row $W phase)
  [ "$p" = hibernated ] && break
  i=${i:-0}; [ $((i % 5)) = 0 ] && printf '  web: %-10s no traffic for %5s s\n' "$p" "$(row $W idle_secs)"; i=$((i + 1))
  sleep 2
  [ "$(secs $t0 $(now) | cut -d. -f1)" -gt $((IDLE + 60)) ] && { echo; echo "  web did not go to sleep"; break; }
done
printf '  web: %-10s after %s s of waiting (ledger: action hibernate)\n' "$(row $W phase)" "$(secs $t0 $(now))"
echo "  app-3 and app-4 are opted in too; app-1 and app-2 are not, so they stay up."

say "4. One request: the host wakes web"
out=$($CURL -sk -o $NULL -w '%{http_code} %{time_starttransfer}' --resolve $HOST:443:$VIRTAX_API https://$HOST/)
echo "  HTTP ${out% *}, first byte after ${out#* } s, wake included"
sleep 2; echo "  web is $(phase $W) again"

say "5. The invoice (demo prices, made up)"
tally invoice --machine web
echo "  every machine on the node, since the last reset:"; tally invoice | tail -1

say "6. Exact bytes: 10 000 000 B from app-1 to app-2"
A=$(id_of app-1); C=$(id_of app-2); CIP=$(ip_of $C); AT=$(tapof $A); CT=$(tapof $C)
./vx machine exec $C -- sh -c 'killall rr 2>/dev/null; nohup /root/rr rx 9100 >/dev/null 2>&1 </dev/null & echo' >/dev/null 2>&1
sleep 2
as0=$(row $A sent_bytes); cr0=$(row $C recv_bytes)
ar0=$(cat /sys/class/net/$AT/statistics/rx_bytes); ct0=$(cat /sys/class/net/$CT/statistics/tx_bytes)
./vx machine exec $A -- sh -c "/root/rr tx $CIP 9100 10000000" >/dev/null 2>&1
sleep 3
ds=$(( $(row $A sent_bytes) - as0 )); dk=$(( $(cat /sys/class/net/$AT/statistics/rx_bytes) - ar0 ))
dr=$(( $(row $C recv_bytes) - cr0 )); dt=$(( $(cat /sys/class/net/$CT/statistics/tx_bytes) - ct0 ))
v() { [ "$1" = "$2" ] && echo "${G}equal${N}" || echo "${R}differ by $(( $1 - $2 ))${N}"; }
printf '  app-1 sent      Tally %10s B   kernel (tap rx) %10s B   %s\n' $ds $dk "$(v $ds $dk)"
printf '  app-2 received  Tally %10s B   kernel (tap tx) %10s B   %s\n' $dr $dt "$(v $dr $dt)"
echo "  (10 000 000 B of payload plus TCP/IP and Ethernet headers: L2 frames, as the tap carries them)"

say "Done in $(secs $START $(now)) s"
