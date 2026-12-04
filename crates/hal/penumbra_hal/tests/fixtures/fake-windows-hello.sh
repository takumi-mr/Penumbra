#!/bin/sh
# Stand-in for the Windows Hello helper. $1 selects the behaviour, $2 holds the RSA fixtures.
mode=$1
fixtures=$2
encode() { base64 <"$fixtures/$1" | tr -d '\n'; }
while read -r command name data; do
    case "$mode:$command" in
    ok:open | noisy:open | replaced:open | deny-sign:open) reply="ok $(encode rsa2048-public.der)" ;;
    ok:sign | noisy:sign) reply="ok $(encode rsa2048-public.der) $(encode rsa2048-signature.bin)" ;;
    replaced:sign) reply="ok $(encode rsa1024-public.der) $(encode rsa1024-signature.bin)" ;;
    deny-sign:sign) reply="denied UserCanceled" ;;
    ok:delete) reply="ok" ;;
    weak:open) reply="ok $(encode rsa1024-public.der)" ;;
    unsupported:*) reply="error Windows Hello is not set up for this user" ;;
    exit:*) exit 0 ;;
    silent:*) continue ;;
    *) reply="surprise" ;;
    esac
    if [ "$mode" = noisy ]; then echo "WARNING: something unrelated"; fi
    echo "penumbra $reply"
done
