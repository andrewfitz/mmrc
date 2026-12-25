#!/bin/sh
# What macOS's codesign makes of an identity in a keychain of its own, as `src/signing.rs` makes
# it. For a CI machine: it adds that keychain to the user's search list for a moment.
set -u
[ "${GITHUB_ACTIONS:-}" = true ] || { echo "only on a GitHub machine: it changes the keychain search list" >&2; exit 1; }
d=$(mktemp -d)
kc=$d/t.keychain-db
printf '[req]\ndistinguished_name=dn\nprompt=no\nx509_extensions=ext\n[dn]\nCN=check\n[ext]\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=critical,codeSigning\nbasicConstraints=critical,CA:false\n' > "$d/c.cnf"
/usr/bin/openssl version
/usr/bin/openssl req -x509 -newkey rsa:2048 -nodes -keyout "$d/k.pem" -out "$d/c.pem" -days 100 -config "$d/c.cnf" 2>/dev/null
/usr/bin/openssl pkcs12 -export -inkey "$d/k.pem" -in "$d/c.pem" -out "$d/i.p12" -passout pass:pw
security create-keychain -p pw "$kc"
security set-keychain-settings "$kc"
security unlock-keychain -p pw "$kc"
security import "$d/i.p12" -k "$kc" -P pw -T /usr/bin/codesign
security set-key-partition-list -S apple-tool:,apple: -s -k pw "$kc" > /dev/null
echo "-- identities"; security find-identity -p codesigning "$kc"
hash=$(security find-identity -p codesigning "$kc" | sed -n 's/^ *1) \([0-9A-F]*\) .*/\1/p' | head -1)
echo "-- search list"; security list-keychains; security default-keychain
try() {
  echo "-- $1"; shift
  cp /usr/bin/true "$d/true"
  /usr/bin/codesign -f "$@" --timestamp=none "$d/true"; echo "exit $?"
}
try "by hash, its keychain" -s "$hash" --keychain "$kc"
try "by name, its keychain" -s check --keychain "$kc"
real=$(cd "$d" && pwd -P)/t.keychain-db
try "by hash, its keychain's real path" -s "$hash" --keychain "$real"
# A search list of its own, under a HOME of its own: the user's stays as it is.
mkdir -p "$d/home/Library/Preferences"
HOME="$d/home" security list-keychains -d user -s "$kc"; echo "own list: exit $?"
find "$d/home" -type f
echo "-- the own list"; HOME="$d/home" security list-keychains -d user
echo "-- the user's list"; security list-keychains -d user
cp /usr/bin/true "$d/true"
echo "-- by hash, own HOME"
HOME="$d/home" /usr/bin/codesign -f -s "$hash" --keychain "$kc" --timestamp=none "$d/true"; echo "exit $?"
/usr/bin/codesign -v "$d/true"; echo "verified: exit $?"
echo "-- the user's list after"; security list-keychains -d user
security list-keychains -d user > "$d/list"
sed 's/^ *//' "$d/list" | xargs security list-keychains -d user -s "$kc"
try "by hash, listed" -s "$hash"
try "by hash, listed and named" -s "$hash" --keychain "$kc"
sed 's/^ *//' "$d/list" | xargs security list-keychains -d user -s
echo "-- search list after"; security list-keychains
