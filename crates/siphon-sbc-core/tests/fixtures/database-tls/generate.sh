#!/usr/bin/env bash
# Writes the certificates the database TLS tests use, and the end-point hash of each leaf as openssl
# computes it. Run from this directory; the output is committed, so this only needs running again to
# replace them. Only the DER leaves, the CA bundle and the hashes are kept; every key is thrown away.
#
# Each leaf is signed by a test CA whose key type and digest decide the leaf's signature algorithm, which
# is what RFC 5929's tls-server-end-point hash follows:
#   rsa-sha256    RSA CA, sha256WithRSAEncryption        -> SHA-256
#   rsa-sha1      RSA CA, sha1WithRSAEncryption          -> SHA-256 (RFC 5929 4.1: SHA-1 is upgraded)
#   rsa-sha512    RSA CA, sha512WithRSAEncryption        -> SHA-512
#   rsa-pss       RSA CA, RSASSA-PSS                     -> no binding
#   ecdsa-sha256  EC CA, ecdsa-with-SHA256               -> SHA-256
#   ecdsa-sha384  EC CA, ecdsa-with-SHA384               -> SHA-384
#   ed25519       Ed25519 CA, Ed25519                    -> no binding
set -euo pipefail
cd "$(dirname "$0")"

days=36500
subject() { printf '/CN=%s' "$1"; }

ca() {
    local name=$1 algorithm=$2 digest=$3
    case $algorithm in
        rsa) openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out "$name.key" ;;
        ec) openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-384 -out "$name.key" ;;
        ed25519) openssl genpkey -algorithm ED25519 -out "$name.key" ;;
    esac
    local digest_flag=()
    [[ -n $digest ]] && digest_flag=("-$digest")
    openssl req -x509 -new -key "$name.key" "${digest_flag[@]}" -days $days -subj "$(subject "test $name")" \
        -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign,cRLSign" \
        -out "$name.crt"
}

leaf() {
    local name=$1 key_algorithm=$2 ca_name=$3
    shift 3
    case $key_algorithm in
        rsa) openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out "$name.key" ;;
        ec) openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$name.key" ;;
        ed25519) openssl genpkey -algorithm ED25519 -out "$name.key" ;;
    esac
    openssl req -new -key "$name.key" -subj "$(subject postgres.test)" -out "$name.csr"
    cat > "$name.ext" <<EXT
basicConstraints=critical,CA:FALSE
keyUsage=critical,digitalSignature,keyEncipherment
extendedKeyUsage=serverAuth
subjectAltName=IP:127.0.0.1,IP:::1,DNS:postgres.test
EXT
    openssl x509 -req -in "$name.csr" -CA "$ca_name.crt" -CAkey "$ca_name.key" -CAcreateserial \
        -days $days -extfile "$name.ext" "$@" -out "$name.crt"
    openssl x509 -in "$name.crt" -outform der -out "$name.der"
    rm "$name.csr" "$name.ext"
}

ca ca-rsa rsa sha256
ca ca-ec ec sha384
ca ca-ed25519 ed25519 ""

leaf rsa-sha256 rsa ca-rsa -sha256
leaf rsa-sha1 rsa ca-rsa -sha1
leaf rsa-sha512 rsa ca-rsa -sha512
leaf rsa-pss rsa ca-rsa -sha256 -sigopt rsa_padding_mode:pss -sigopt rsa_pss_saltlen:32
leaf ecdsa-sha256 ec ca-ec -sha256
leaf ecdsa-sha384 ec ca-ec -sha384
leaf ed25519 ed25519 ca-ed25519

# One file holding every CA a leaf is signed by: the CA file a client is given may hold several.
cat ca-rsa.crt ca-ec.crt ca-ed25519.crt > ca-bundle.crt

# The hash each leaf's channel binding must carry, by openssl rather than by the code under test.
{
    for name in rsa-sha256 rsa-sha1 ecdsa-sha256; do
        printf '%s sha256 %s\n' "$name" "$(openssl dgst -sha256 -r "$name.der" | cut -d' ' -f1)"
    done
    printf '%s sha384 %s\n' ecdsa-sha384 "$(openssl dgst -sha384 -r ecdsa-sha384.der | cut -d' ' -f1)"
    printf '%s sha512 %s\n' rsa-sha512 "$(openssl dgst -sha512 -r rsa-sha512.der | cut -d' ' -f1)"
} > expected-end-point-hashes.txt

for name in rsa-sha256 rsa-sha1 rsa-sha512 rsa-pss ecdsa-sha256 ecdsa-sha384 ed25519; do
    printf '%s: ' "$name"
    openssl x509 -in "$name.crt" -noout -text | grep -m1 'Signature Algorithm' | sed 's/^ *//'
done

rm -f ./*.srl ./*.key ./*.crt.tmp ca-rsa.crt ca-ec.crt ca-ed25519.crt rsa-*.crt ecdsa-*.crt ed25519.crt
