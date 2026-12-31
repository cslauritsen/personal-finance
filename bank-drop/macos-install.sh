#!/bin/bash
# Builds, signs, installs and restarts bank-drop on macOS.
#
# macOS ties "Allow access to files on a removable volume" to a rule for recognising the
# program. Without a certificate that rule is the hash of one build, so it asks again after
# every rebuild. This signs each build with one self-signed certificate, made on the first
# run and kept in your login keychain, so the rule stays the same.
#
# Run it in Terminal: the first run needs you to approve using the key.
set -euo pipefail

cert="bank-drop local signing"
root="$(cd "$(dirname "$0")/.." && pwd)"
bin="${BANK_DROP_BIN:-$(command -v bank-drop || true)}"
bin="${bin:-${CARGO_HOME:-$HOME/.cargo}/bin/bank-drop}"

# The LaunchAgent, from its file name (<label>.plist).
label="${BANK_DROP_LABEL:-}"
if [ -z "$label" ]; then
  for p in "$HOME"/Library/LaunchAgents/*.bank-drop.plist; do
    [ -e "$p" ] || continue
    [ -z "$label" ] || { echo "Several LaunchAgents match; set BANK_DROP_LABEL." >&2; exit 1; }
    label="$(basename "$p" .plist)"
  done
fi

umask 077
tmp="$(mktemp -d)"
new="$bin.new"
trap 'rm -rf "$tmp" "$new"' EXIT

if ! security find-certificate -c "$cert" >/dev/null 2>&1; then
  echo "Making the signing certificate '$cert' in your login keychain."
  cat > "$tmp/cert.cnf" <<CNF
[req]
distinguished_name = dn
x509_extensions = v3
prompt = no
[dn]
CN = $cert
[v3]
basicConstraints = critical,CA:false
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
CNF
  /usr/bin/openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -config "$tmp/cert.cnf" \
    -keyout "$tmp/key.pem" -out "$tmp/cert.pem" 2>/dev/null
  pass="$(/usr/bin/openssl rand -hex 16)"
  /usr/bin/openssl pkcs12 -export -name "$cert" -inkey "$tmp/key.pem" -in "$tmp/cert.pem" \
    -out "$tmp/id.p12" -passout "pass:$pass"
  # -x: the private key can't be exported again. -T: only codesign may ask to use it.
  security import "$tmp/id.p12" -k "$HOME/Library/Keychains/login.keychain-db" \
    -P "$pass" -x -T /usr/bin/codesign
  rm -f "$tmp/key.pem" "$tmp/id.p12"
fi

# By hash, so a second certificate of that name can't be picked by accident.
id="$(security find-certificate -c "$cert" -Z | awk '/^SHA-1 hash:/ { print $3; exit }')"
[ -n "$id" ] || { echo "Can't read the certificate '$cert'." >&2; exit 1; }

(cd "$root" && cargo build --release --locked -p bank-drop)

# Signed next to its destination, then moved, so a running server keeps its old file.
install -m 755 "$root/target/release/bank-drop" "$new"
echo "Signing. If macOS asks, enter your password and click Always Allow."
codesign --force --sign "$id" --identifier "${label:-bank-drop}" --timestamp=none "$new"
rule="$(codesign -d -r- "$new" 2>/dev/null)"
case "$rule" in
  *certificate*) ;;
  *) echo "The signature has no certificate; nothing was installed." >&2; exit 1 ;;
esac
codesign --verify "$new"
mv -f "$new" "$bin"
echo "Installed $bin"

if [ -z "$label" ]; then
  echo "No LaunchAgent found, so nothing was restarted."
  exit 0
fi
launchctl kickstart -k "gui/$(id -u)/$label"
for _ in $(seq 20); do
  if "$bin" health >/dev/null 2>&1; then
    echo "bank-drop is running."
    exit 0
  fi
  sleep 1
done
echo "bank-drop isn't answering yet. If macOS asks about files on a removable volume, click Allow."
