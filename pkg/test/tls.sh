# Certificates for testing kpkg over HTTPS: a CA (DIR/ca.crt, for /etc/kpkg/ca/) and a
# server certificate signed by it for the IP address ADDR (DIR/server.{crt,key}).
#   bash pkg/test/tls.sh DIR ADDR
set -euo pipefail
d=$1 addr=$2
mkdir -p "$d"
[ -f "$d/server.crt" ] && [ "$(cat "$d/addr" 2>/dev/null)" = "$addr" ] && exit 0
openssl req -x509 -newkey rsa:2048 -nodes -keyout "$d/ca.key" -out "$d/ca.crt" -days 3650 \
  -subj /CN=kpkg-test-ca -addext basicConstraints=critical,CA:TRUE -addext keyUsage=critical,keyCertSign >/dev/null 2>&1
openssl req -newkey rsa:2048 -nodes -keyout "$d/server.key" -out "$d/server.csr" -subj /CN=kpkg-test >/dev/null 2>&1
printf 'subjectAltName=IP:%s\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n' "$addr" > "$d/ext"
openssl x509 -req -in "$d/server.csr" -CA "$d/ca.crt" -CAkey "$d/ca.key" -CAcreateserial -days 3650 \
  -extfile "$d/ext" -out "$d/server.crt" >/dev/null 2>&1
echo "$addr" > "$d/addr"
