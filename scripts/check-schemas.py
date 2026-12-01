#!/usr/bin/env python3
"""Check that kryphocron's published lexicon schemas match this repo.

Each lexicon is published as a com.atproto.lexicon.schema record in the
publishing account's repo: rkey = the lexicon's NSID, value = the lexicon
JSON plus "$type": "com.atproto.lexicon.schema". Resolvers find the account
through a DNS TXT record per NSID authority, e.g.
_lexicon.feed.kryphocron.tools -> "did=did:plc:...".

This script reads only. For every lexicon under lexicons/ it fetches the
published record and compares it with the file, and it checks each
authority's _lexicon TXT record. It exits 0 when everything matches.

Usage (Python 3.9+, standard library only):

  python3 scripts/check-schemas.py
  python3 scripts/check-schemas.py --did did:plc:XXXX --pds https://pds.example
"""

import argparse
import glob
import json
import os
import sys
import urllib.error
import urllib.parse
import urllib.request

COLLECTION = "com.atproto.lexicon.schema"
DEFAULT_DID = "did:plc:femlcrrqw5ja23dlsqc6qtgy"
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


def http_json(url):
    # Python's default User-Agent is refused by some proxies (403).
    req = urllib.request.Request(url, headers={"User-Agent": "check-schemas/1"})
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            return resp.status, json.load(resp)
    except urllib.error.HTTPError as e:
        try:
            return e.code, json.load(e)
        except ValueError:
            return e.code, {"error": str(e)}


def load_lexicons():
    lexicons = []
    for path in sorted(glob.glob(os.path.join(ROOT, "lexicons", "**", "*.json"), recursive=True)):
        with open(path) as f:
            lex = json.load(f)
        if lex.get("lexicon") != 1 or "id" not in lex or "defs" not in lex:
            sys.exit(f"not a lexicon v1 document: {path}")
        lexicons.append(lex)
    return lexicons


def schema_record(lex):
    return {"$type": COLLECTION, **lex}


def authority_domain(nsid):
    """tools.kryphocron.feed.post -> feed.kryphocron.tools"""
    return ".".join(reversed(nsid.split(".")[:-1]))


def dns_txt(name):
    url = "https://dns.google/resolve?" + urllib.parse.urlencode({"name": name, "type": "TXT"})
    _, d = http_json(url)
    return [a["data"].strip('"') for a in d.get("Answer", []) if a.get("type") == 16]


def resolve_pds(did):
    if did.startswith("did:plc:"):
        _, doc = http_json(f"https://plc.directory/{did}")
    elif did.startswith("did:web:"):
        _, doc = http_json(f"https://{did[len('did:web:'):]}/.well-known/did.json")
    else:
        sys.exit(f"unsupported DID method: {did}")
    for s in doc.get("service", []):
        if s.get("id") in ("#atproto_pds", f"{did}#atproto_pds"):
            return s["serviceEndpoint"].rstrip("/")
    sys.exit(f"no #atproto_pds service in the DID document for {did}")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--did", default=DEFAULT_DID, help=f"DID of the publishing account (default {DEFAULT_DID})")
    ap.add_argument("--pds", help="PDS URL (default: from the DID document)")
    args = ap.parse_args()

    lexicons = load_lexicons()
    pds = args.pds or resolve_pds(args.did)
    print(f"{len(lexicons)} lexicons; account {args.did} on {pds}")

    problems = 0
    for domain in sorted({authority_domain(lex["id"]) for lex in lexicons}):
        name = f"_lexicon.{domain}"
        found = dns_txt(name)
        good = f"did={args.did}" in found
        problems += not good
        print(f"  dns {name}: {'ok' if good else 'MISSING or wrong'} {found or ''}")

    for lex in lexicons:
        q = urllib.parse.urlencode({"repo": args.did, "collection": COLLECTION, "rkey": lex["id"]})
        status, d = http_json(f"{pds}/xrpc/com.atproto.repo.getRecord?{q}")
        if status != 200:
            state = f"NOT PUBLISHED ({status} {d.get('error')} {d.get('message', '')})"
        elif d.get("value") == schema_record(lex):
            state = "up to date"
        else:
            state = "DIFFERS from the file"
        problems += state != "up to date"
        print(f"  {lex['id']}: {state}")

    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
