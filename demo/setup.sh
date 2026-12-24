#!/usr/bin/env bash
# demo/setup.sh: run once before demo/run.sh, off camera (as root).
#
# Makes sure the five demo machines exist, all on tally-net:
#   web            nginx, behind the waking host $HOST, opted in to sleep
#   app-1, app-2   alpine with the rr tool: the exact-byte transfer
#   app-3, app-4   alpine, opted in to sleep: they go to sleep on their own
# then stops anything that sends traffic and puts all five to sleep, so that
# run.sh starts from five sleeping machines.
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
VX_DIR=${VX_DIR:-/home/ankit/virtax}
export VIRTAX_API=${VIRTAX_API:-172.22.61.39}
HOST=${HOST:-web.172-22-61-39.sslip.io}
cd "$VX_DIR"
export VIRTAX_API_KEY="$(cat .virtax-state/api-key)"
id_of() { ./vx "$1" list --json | python3 -I -c "import sys,json;d=json.load(sys.stdin);d=next(v for v in d.values() if isinstance(v,list));m=[x for x in d if x.get('name')=='$2'];print(m[0]['id'] if m else '')"; }
phase() { ./vx machine list --json | python3 -I -c "import sys,json;m=[x for x in json.load(sys.stdin)['machines'] if x['id']=='$1'];print(m[0]['phase'] if m else '')"; }
NET=$(id_of network tally-net)
[ -n "$NET" ] || { echo "no network named tally-net"; exit 1; }

mk() { # name image memory [command...]
  local n=$1 img=$2 mem=$3; shift 3
  [ -n "$(id_of machine $n)" ] && return
  echo "creating $n ($img, $mem)"
  ./vx disk from-image $img --name $n-disk >/dev/null; local D=$(id_of disk $n-disk); ./vx disk wait $D >/dev/null
  ./vx machine create $D --name $n --cpus 1 --memory $mem --net eth0=$NET "$@" >/dev/null
  ./vx machine wait $(id_of machine $n) running >/dev/null 2>&1
}
mk web docker.io/library/nginx:alpine 256M
for n in app-1 app-2 app-3 app-4; do mk $n docker.io/library/alpine:3.21 128M -- sleep 2147483647; done
W=$(id_of machine web)
./vx machine update $W --label tally.sleep=yes >/dev/null
for n in app-3 app-4; do ./vx machine update $(id_of machine $n) --label tally.sleep=yes >/dev/null; done

# The waking host for web.
H=$(./vx host list --json | python3 -I -c "import sys,json;h=[h for h in json.load(sys.stdin)['hosts'] if h['hostname']=='$HOST'];print(h[0]['id']+' '+(h[0].get('to') or {}).get('machine','') if h else '')")
if [ -z "$H" ]; then
  ./vx host create $HOST --to $W:80 --wakes >/dev/null; ./vx host wait $HOST >/dev/null 2>&1
elif [ "${H#* }" != "$W" ]; then
  ./vx host route ${H%% *} --to $W:80 >/dev/null
fi

# Everyone awake, rr in app-1 and app-2, no background traffic.
for n in web app-1 app-2 app-3 app-4; do
  M=$(id_of machine $n)
  case $(phase $M) in
    hibernated) ./vx machine wake $M --wait >/dev/null 2>&1 ;;
    stopped) ./vx machine start $M >/dev/null 2>&1; ./vx machine wait $M running >/dev/null 2>&1 ;;
  esac
done
gcc -O2 -static -o /tmp/rr "$HERE/../bench/rr.c" || exit 1
for n in app-1 app-2; do
  M=$(id_of machine $n)
  ./vx machine exec $M --input -- sh -c 'cat > /root/rr && chmod +x /root/rr' < /tmp/rr
  ./vx machine exec $M -- sh -c 'killall rr 2>/dev/null; true' >/dev/null 2>&1
done
sleep 2
for n in web app-1 app-2 app-3 app-4; do
  M=$(id_of machine $n)
  [ "$(phase $M)" = running ] && ./vx machine hibernate $M --wait >/dev/null 2>&1
  echo "  $n: $(phase $M)"
done
echo "ready: run demo/run.sh"
