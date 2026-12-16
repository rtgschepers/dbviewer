#!/bin/sh
# Creates the self-signed identity bundle.sh signs with (run once); macOS still asks once per rebuild
# since it has no Team ID. Same identity as the Go build's darwin:setup:signing task.
set -eu
name="DB Viewer Code Signing"
if security find-identity -v -p codesigning | grep -qF "\"$name\""; then
  echo "Code-signing identity \"$name\" already exists"
  exit 0
fi
dir="$HOME/.config/dbviewer-signing"
p12="$dir/dbviewer-signing.p12"
crt="$dir/dbviewer-signing.crt"
keychain="$HOME/Library/Keychains/login.keychain-db"
# A rerun after a failed import or a declined trust prompt reuses the files instead of adding a second identity.
if [ -e "$p12" ] && [ -e "$crt" ]; then
  echo "Reusing $p12"
else
  mkdir -p "$dir"
  chmod 700 "$dir"
  printf '%s\n' '[req]' 'distinguished_name = dn' 'prompt = no' 'x509_extensions = ext' \
    '[dn]' "CN = $name" \
    '[ext]' 'basicConstraints = critical,CA:false' 'keyUsage = critical,digitalSignature' \
    'extendedKeyUsage = critical,codeSigning' > "$dir/req.cnf"
  openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -config "$dir/req.cnf" \
    -keyout "$dir/dbviewer-signing.key" -out "$crt"
  openssl rand -hex 24 > "$dir/p12-password"
  # Legacy PBE and SHA1 MAC: security import rejects the OpenSSL 3 defaults.
  openssl pkcs12 -export -name "$name" -inkey "$dir/dbviewer-signing.key" -in "$crt" \
    -keypbe PBE-SHA1-3DES -certpbe PBE-SHA1-3DES -macalg sha1 \
    -passout file:"$dir/p12-password" -out "$p12"
  rm -f "$dir/dbviewer-signing.key" "$dir/req.cnf"
  chmod 600 "$p12" "$dir/p12-password" "$crt"
fi
if ! security find-certificate -c "$name" "$keychain" >/dev/null 2>&1; then
  security import "$p12" -k "$keychain" -P "$(cat "$dir/p12-password")" -T /usr/bin/codesign
fi
echo "Approve the macOS trust prompt"
security add-trusted-cert -r trustRoot -p codeSign -k "$keychain" "$crt"
security find-identity -v -p codesigning | grep -F "\"$name\""
