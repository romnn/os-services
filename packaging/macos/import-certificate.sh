#!/bin/bash
# Lets codesign on one of GitHub's Macs use the certificate in
# $MACOS_CERTIFICATE, a .p12 file in base64, whose password is in
# $MACOS_CERTIFICATE_PASSWORD (docs/development.md).
set -euo pipefail

# A keychain of its own, which lasts as long as the runner does.
keychain=$RUNNER_TEMP/signing.keychain-db
keychain_password=$(uuidgen)
certificate=$RUNNER_TEMP/certificate.p12
base64 --decode <<< "$MACOS_CERTIFICATE" > "$certificate"

security create-keychain -p "$keychain_password" "$keychain"
security set-keychain-settings "$keychain"
security unlock-keychain -p "$keychain_password" "$keychain"
# Nobody can take the key out of the keychain again (-x).
security import "$certificate" -x -k "$keychain" -P "$MACOS_CERTIFICATE_PASSWORD" -T /usr/bin/codesign
rm "$certificate"
# codesign may use the key without asking.
security set-key-partition-list -S apple-tool:,apple: -s -k "$keychain_password" "$keychain" > /dev/null
# codesign looks for the certificate in these.
security list-keychains -d user -s "$keychain" login.keychain-db
