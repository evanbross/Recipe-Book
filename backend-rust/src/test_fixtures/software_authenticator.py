"""A software WebAuthn authenticator for the Rust tests (backend-rust/src/webauthn.rs).

Usage: software_authenticator.py ALG RP_ID ORIGIN REG_CHALLENGE_B64URL AUTH_CHALLENGE_B64URL SIGN_COUNT

ALG is es256, eddsa or rs256. Prints one JSON object: the credential a browser would send
for registration and for an assertion, plus the COSE public key. Before printing, it checks
both with py_webauthn (the library the Python backend uses), so the Rust tests can rely on
this output being valid by that library's standard, not just this script's.
"""
import base64
import hashlib
import json
import sys

import cbor2
from cryptography.hazmat.primitives import hashes
from cryptography.hazmat.primitives.asymmetric import ec, ed25519, padding, rsa
from cryptography.hazmat.primitives.asymmetric.utils import Prehashed  # noqa: F401
from webauthn import verify_authentication_response, verify_registration_response


def b64(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


def unb64(text: str) -> bytes:
    return base64.urlsafe_b64decode(text + "=" * (-len(text) % 4))


alg, rp_id, origin, reg_challenge, auth_challenge, sign_count = sys.argv[1:7]
sign_count = int(sign_count)
credential_id = hashlib.sha256(alg.encode()).digest()[:16]

if alg == "es256":
    key = ec.generate_private_key(ec.SECP256R1())
    numbers = key.public_key().public_numbers()
    cose = {1: 2, 3: -7, -1: 1, -2: numbers.x.to_bytes(32, "big"), -3: numbers.y.to_bytes(32, "big")}
    sign = lambda message: key.sign(message, ec.ECDSA(hashes.SHA256()))
elif alg == "eddsa":
    key = ed25519.Ed25519PrivateKey.generate()
    from cryptography.hazmat.primitives import serialization
    raw = key.public_key().public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw)
    cose = {1: 1, 3: -8, -1: 6, -2: raw}
    sign = lambda message: key.sign(message)
elif alg == "rs256":
    key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    numbers = key.public_key().public_numbers()
    cose = {1: 3, 3: -257, -1: numbers.n.to_bytes(256, "big"), -2: numbers.e.to_bytes(3, "big")}
    sign = lambda message: key.sign(message, padding.PKCS1v15(), hashes.SHA256())
else:
    sys.exit(f"unknown algorithm {alg}")

rp_hash = hashlib.sha256(rp_id.encode()).digest()
cose_bytes = cbor2.dumps(cose)

reg_client = json.dumps({"type": "webauthn.create", "challenge": reg_challenge, "origin": origin, "crossOrigin": False}).encode()
reg_auth = rp_hash + bytes([0x01 | 0x04 | 0x08 | 0x10 | 0x40]) + sign_count.to_bytes(4, "big") + bytes(16) \
    + len(credential_id).to_bytes(2, "big") + credential_id + cose_bytes
registration = {
    "id": b64(credential_id), "rawId": b64(credential_id), "type": "public-key",
    "response": {
        "clientDataJSON": b64(reg_client),
        "attestationObject": b64(cbor2.dumps({"fmt": "none", "attStmt": {}, "authData": reg_auth})),
        "transports": ["internal"],
    },
}
verified = verify_registration_response(
    credential=registration, expected_challenge=unb64(reg_challenge), expected_rp_id=rp_id, expected_origin=origin,
)
assert verified.credential_id == credential_id
assert verified.credential_public_key == cose_bytes

new_count = sign_count + 1
auth_client = json.dumps({"type": "webauthn.get", "challenge": auth_challenge, "origin": origin, "crossOrigin": False}).encode()
auth_data = rp_hash + bytes([0x01 | 0x04 | 0x08 | 0x10]) + new_count.to_bytes(4, "big")
signature = sign(auth_data + hashlib.sha256(auth_client).digest())
assertion = {
    "id": b64(credential_id), "rawId": b64(credential_id), "type": "public-key",
    "response": {
        "clientDataJSON": b64(auth_client), "authenticatorData": b64(auth_data),
        "signature": b64(signature), "userHandle": b64(b"handle"),
    },
}
checked = verify_authentication_response(
    credential=assertion, expected_challenge=unb64(auth_challenge), expected_rp_id=rp_id, expected_origin=origin,
    credential_public_key=cose_bytes, credential_current_sign_count=sign_count,
)
assert checked.new_sign_count == new_count

print(json.dumps({
    "registration": registration, "assertion": assertion, "public_key": b64(cose_bytes),
    "credential_id": b64(credential_id), "new_sign_count": new_count,
}))
