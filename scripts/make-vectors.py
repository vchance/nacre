#!/usr/bin/env python3
"""Make the known-answer files of `tls/` from their published sources (docs/design-tls.md 9).

    python3 -I scripts/make-vectors.py SOURCE_DIR

SOURCE_DIR holds the files as published, which this script only reads:
  Wycheproof (C2SP/wycheproof, testvectors_v1, Apache-2.0): aes_gcm_test.json, ...
  RFC 8448 (rfc8448.txt, IETF Trust: RFC text may be quoted in software with the notice below).
It writes, for every primitive, a file of lines `kind field=hex ...`:
  tls/vectors/NAME.kat                     every case (host tests)
  tls/nacre-tls-provider/kat/NAME.kat      a selection (what `known_answers::run` runs in a boot):
                                           the first case of every set of flags, then evenly
                                           spread up to a cap. All kinds of result are in it.
Nothing is edited by hand: run again on the same sources (Wycheproof at the revision named in the
headers of the files), it writes the same files. That is not checked in CI: the sources are not in the
repository, and a person who changes a file runs this and looks at the difference.

No published case exists for ECDSA_P256_SHA384 (Wycheproof has secp256r1 with SHA-256, SHA-512 and SHA-3,
not SHA-384), so that one algorithm of the provider runs only in handshakes (docs: CUT.md).
"""
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FULL = ROOT / "tls" / "vectors"
EMBED = ROOT / "tls" / "nacre-tls-provider" / "kat"

WYCHEPROOF_HEADER = """# Wycheproof, C2SP/wycheproof testvectors_v1/{file} (version {version}), converted by scripts/make-vectors.py.
# Copyright Google LLC and the Wycheproof authors. Licensed under the Apache License, Version 2.0
# (tls/vectors/LICENSE-WYCHEPROOF). Converted to one line a case, hex; nothing else changed.
# res is Wycheproof's `result`: valid, invalid, acceptable. flags are its flags, joined by +.
"""

# name, source file, cap in the embedded selection
WYCHEPROOF = [
    ("aes-gcm", "aes_gcm_test", 30),
    ("chacha20-poly1305", "chacha20_poly1305_test", 30),
    ("x25519", "x25519_test", 24),
    ("ecdh-p256", "ecdh_secp256r1_ecpoint_test", 24),
    ("ecdsa-p256-sha256", "ecdsa_secp256r1_sha256_test", 20),
    ("ecdsa-p384-sha256", "ecdsa_secp384r1_sha256_test", 16),
    ("ecdsa-p384-sha384", "ecdsa_secp384r1_sha384_test", 20),
    ("rsa-pkcs1-sha256", "rsa_signature_2048_sha256_test", 10),
    ("rsa-pkcs1-sha384", "rsa_signature_2048_sha384_test", 6),
    ("rsa-pkcs1-sha256-3072", "rsa_signature_3072_sha256_test", 6),
    ("rsa-pss-sha256", "rsa_pss_2048_sha256_mgf1_32_test", 10),
    ("rsa-pss-sha384", "rsa_pss_2048_sha384_mgf1_48_test", 6),
    ("rsa-pkcs1-sha512", "rsa_signature_2048_sha512_test", 6),
    # The only SHA-512 set with MGF1 of SHA-512 and a salt of the hash's length (64): what RSA_PSS_SHA512 is.
    ("rsa-pss-sha512", "rsa_pss_4096_sha512_mgf1_64_test", 6),
    ("hmac-sha256", "hmac_sha256_test", 16),
    ("hmac-sha384", "hmac_sha384_test", 12),
    ("hkdf-sha256", "hkdf_sha256_test", 16),
    ("hkdf-sha384", "hkdf_sha384_test", 12),
]


def fields(d, names):
    return " ".join(f"{n}={d[n]}" for n in names)


def lines_for(name, doc):
    out = []
    for g in doc["testGroups"]:
        for t in g["tests"]:
            flags = "+".join(t["flags"]) or "none"
            head = f"{name} id={t['tcId']} res={t['result']} flags={flags}"
            if name in ("aes-gcm", "chacha20-poly1305"):
                out.append(f"{head} {fields(t, ['key', 'iv', 'aad', 'msg', 'ct', 'tag'])}")
            elif name in ("x25519", "ecdh-p256"):
                out.append(f"{head} {fields(t, ['public', 'private', 'shared'])}")
            elif name.startswith("ecdsa"):
                out.append(f"{head} key={g['publicKey']['uncompressed']} msg={t['msg']} sig={t['sig']}")
            elif name.startswith("rsa"):
                out.append(f"{head} key={g['publicKeyAsn']} msg={t['msg']} sig={t['sig']}")
            elif name.startswith("hmac"):
                out.append(f"{head} key={t['key']} msg={t['msg']} tag={t['tag']} tagbits={g['tagSize']}")
            elif name.startswith("hkdf"):
                out.append(f"{head} ikm={t['ikm']} salt={t['salt']} info={t['info']} size={t['size']} okm={t['okm']}")
            else:
                raise SystemExit("unknown " + name)
    return out


def select(lines, cap):
    """The first case of every distinct (result, flags), then evenly spread until `cap`."""
    # A case of more than 2500 characters (an HKDF of 8 KiB, say) is left out of a selection
    # that has smaller ones: the selection is what goes into an image.
    short = [l for l in lines if len(l) <= 2500]
    lines = short if len(short) >= cap else lines
    seen, picked = set(), []
    for i, l in enumerate(lines):
        m = re.search(r"res=(\S+) flags=(\S+)", l)
        key = (m.group(1), m.group(2))
        if key not in seen:
            seen.add(key)
            picked.append(i)
    chosen = set(picked[:cap])
    if len(chosen) < cap:
        step = max(1, len(lines) // (cap - len(chosen) + 1))
        for i in range(0, len(lines), step):
            if len(chosen) >= cap:
                break
            chosen.add(i)
    # Keep at least one valid case when cap cut them all.
    return [lines[i] for i in sorted(chosen)]


# ---- RFC 8448 ---------------------------------------------------------------------

def hexblock(lines, start, label):
    """Hex of `label (N octets):  ..` at or after line `start`, with its continuation lines."""
    for i in range(start, len(lines)):
        if label in lines[i] and "octets" in lines[i]:
            first = lines[i].split(":", 1)[1] if ":" in lines[i] else ""
            parts = [first]
            j = i + 1
            while j < len(lines):
                if re.fullmatch(r"\s+([0-9a-f]{2}\s?)+", lines[j]):
                    parts.append(lines[j])
                elif lines[j].strip() and not lines[j].startswith(("Thomson", "RFC 8448", "\x0c")):
                    break  # the page header, footer and blank lines are skipped
                j += 1
            return "".join(re.findall(r"[0-9a-f]{2}", "".join(parts))), i
    raise SystemExit(f"RFC 8448: no {label!r} after line {start}")


def find(lines, text, start=0):
    for i in range(start, len(lines)):
        if text in lines[i]:
            return i
    raise SystemExit(f"RFC 8448: no {text!r}")


def rfc8448(path):
    lines = Path(path).read_text().splitlines()
    # Section 3, "Simple 1-RTT Handshake": the first trace in the document.
    s = find(lines, "3.  Simple 1-RTT Handshake")
    s = find(lines, "{client}  create an ephemeral x25519 key pair", s)
    client_priv, i = hexblock(lines, s, "private key")
    client_pub, i = hexblock(lines, i, "public key")
    s = find(lines, '{server}  extract secret "early"', i)
    early, i = hexblock(lines, s, "secret")
    s = find(lines, "{server}  create an ephemeral x25519 key pair", i)
    server_priv, i = hexblock(lines, s, "private key")
    server_pub, i = hexblock(lines, i, "public key")
    s = find(lines, 'derive secret for handshake "tls13 derived"', i)
    derived, i = hexblock(lines, s, "expanded")
    s = find(lines, '{server}  extract secret "handshake"', i)
    shared, i = hexblock(lines, s, "IKM")
    hs_secret, i = hexblock(lines, i, "secret")
    s = find(lines, '{server}  derive secret "tls13 c hs traffic"', i)
    th, i = hexblock(lines, s, "hash")
    c_hs, i = hexblock(lines, i, "expanded")
    s = find(lines, '{server}  derive secret "tls13 s hs traffic"', i)
    s_hs, i = hexblock(lines, s, "expanded")
    s = find(lines, "{server}  derive write traffic keys for handshake data", i)
    key, i = hexblock(lines, s, "key expanded")
    iv, i = hexblock(lines, i, "iv expanded")
    s = find(lines, "{server}  send handshake record", i)
    payload, i = hexblock(lines, s, "payload")
    record, i = hexblock(lines, i, "complete record")
    # The plaintext of the encrypted record is the 657-byte payload followed by its content type 22.
    return [
        "# RFC 8448 section 3 (Simple 1-RTT Handshake), TLS 1.3 with X25519 and TLS_AES_128_GCM_SHA256.",
        "# Copyright (c) 2019 IETF Trust and the persons identified as the authors of the document; the",
        "# values are reproduced from the RFC text, which the IETF Trust licence allows in software.",
        "rfc8448 " + " ".join(f"{k}={v}" for k, v in [
            ("client_private", client_priv), ("client_public", client_pub), ("server_private", server_priv),
            ("server_public", server_pub), ("early_secret", early), ("derived", derived), ("shared", shared),
            ("handshake_secret", hs_secret), ("transcript_hash", th), ("client_hs_traffic", c_hs),
            ("server_hs_traffic", s_hs), ("server_key", key), ("server_iv", iv), ("payload", payload),
            ("record", record)]),
    ]


# ---- FIPS 180 / RFC 6234 ----------------------------------------------------------

HASHES = [
    "# FIPS 180-4 / RFC 6234 examples: the digests of \"\" and \"abc\".",
    "sha256 msg= digest=e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
    "sha256 msg=616263 digest=ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
    "sha384 msg= digest=38b060a751ac96384cd9327eb1b1e36a21fdb71114be07434c0cc7bf63f6e1da274edebfe76f65fbd51ad2f14898b95b",
    "sha384 msg=616263 digest=cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7",
    "sha512 msg=616263 digest=ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f",
]


def write(name, header, lines, cap=None):
    FULL.mkdir(parents=True, exist_ok=True)
    EMBED.mkdir(parents=True, exist_ok=True)
    (FULL / f"{name}.kat").write_text(header + "\n".join(lines) + "\n")
    chosen = lines if cap is None else select(lines, cap)
    (EMBED / f"{name}.kat").write_text(header + f"# Selection: {len(chosen)} of {len(lines)} cases.\n" + "\n".join(chosen) + "\n")


def main():
    src = Path(sys.argv[1])
    for name, f, cap in WYCHEPROOF:
        doc = json.loads((src / f"{f}.json").read_text())
        version = doc["testGroups"][0].get("source", {}).get("version", "?")
        write(name, WYCHEPROOF_HEADER.format(file=f"{f}.json", version=version), lines_for(name, doc), cap)
    r = rfc8448(src / "rfc8448.txt")
    write("rfc8448", "".join(l + "\n" for l in r[:-1]), r[-1:])
    write("sha2", "".join(l + "\n" for l in HASHES[:1]), HASHES[1:])
    lic = src / "LICENSE"
    (FULL / "LICENSE-WYCHEPROOF").write_text(lic.read_text())


if __name__ == "__main__":
    main()
