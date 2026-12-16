#!/usr/bin/env bash
set -eu

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
fixtures="$root/tests/fixtures"

if [ "$#" -ge 1 ]; then
  out="$1"
  mkdir -p "$out"
else
  out="$(mktemp -d -t redaction-corpus)"
fi
echo "regenerating into $out"
cd "$root"

grep -B2 'checksum' Cargo.lock | head -60 > "$out/01-cargo-lock-checksums.txt"

cat > "$out/01b-wheel-record-checksums.txt" <<'RECORD'
numpy/typing/tests/data/reveal/ufunclike.pyi,sha256=sk_HDVLeOoNeF4VOGHDI0iUT8YHeeOJjxyZTO4q0ddE,1346
numpy/typing/tests/data/reveal/nditer.pyi,sha256=lMTFCFhrKPWQnjEjXOEyJTQIvXTZ0iBcOZKPvQhpEXk,2020
numpy/typing/tests/data/reveal/nested_sequence.pyi,sha256=X6HpKMBFJpUCiChhBpTZYzOO4ZFhWsHpxlj2GkoIPBs,613
numpy/typing/tests/data/reveal/numeric.pyi,sha256=xy-oLnQ0oRhCwxWJZeCrJvKGwkKsRkTUYRcQ8UZDlIU,5252
RECORD

git log -p --max-count=3 -- src/agent/secrets.rs | head -120 \
  > "$out/02-git-log-p.txt"

python3 - "$out/03-minified-js.txt" <<'PY'
import sys

def vlq(n):
    n = (n << 1) if n >= 0 else ((-n << 1) | 1)
    chars = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
    out = ""
    while True:
        digit = n & 31
        n >>= 5
        out += chars[digit | (32 if n else 0)]
        if not n:
            return out

segments = [
    ",".join(vlq(a) + vlq(0) + vlq(b) + vlq(c)
             for a, b, c in ((i % 7, i % 11, (i * 5) % 23) for i in range(g, g + 6)))
    for g in range(0, 60, 6)
]
bundle = (
    '!function(e){var t={};function n(r){if(t[r])return t[r].exports;var o=t[r]='
    '{i:r,l:!1,exports:{}};return e[r].call(o.exports,o,o.exports,n),o.l=!0,o.exports}'
    'n.m=e,n.c=t,n.d=function(e,t,r){n.o(e,t)||Object.defineProperty(e,t,{enumerable:!0,get:r})},'
    'n.p="/static/js/",n(n.s=42)}([function(e,t,n){"use strict";'
    'var r=n(7),o=n(19),i=r.a.env;'
    't.apiKey=i.NEXT_PUBLIC_API_KEY,t.token=o(5).slice(0,8),t.secret=r.a.i18n||"",'
    't.password=null,t.session={key:"sid",maxAge:2592e3};'
    '}])'
)
chunks = (
    '{"runtime~main":"8f4c1b2e9a7d3c60","vendors~app":"3a91ef07bd42c5189e6f",'
    '"pages/settings/api-keys":"c07f13aa9be24d5081cf","pages/login":"5d2e8b74"}'
)
with open(sys.argv[1], "w") as fh:
    fh.write(bundle + "\n")
    fh.write(chunks + "\n")
    fh.write('{"version":3,"file":"main.min.js","sources":["index.js"],"names":[],')
    fh.write('"mappings":"' + ";".join(segments) + '"}\n')
PY

grep -rn 'AKIA\|ghp_\|xox[baprs]-\|eyJ' src/agent/redact.rs \
  | head -20 > "$out/04-repo-credential-fixtures.txt"

openssl req -x509 -newkey rsa:2048 -keyout /dev/null -nodes -days 3650 \
  -subj "/CN=corpus.example.invalid" 2>/dev/null > "$out/05-pem-certificate.txt"

if docker inspect rust:1-slim >/dev/null 2>&1; then
  docker inspect rust:1-slim | head -60 > "$out/06-docker-inspect.txt"
else
  echo "docker unavailable; 06-docker-inspect.txt left for hand curation" >&2
  : > "$out/06-docker-inspect.txt"
fi
cat > "$out/06-kubectl-secret.txt" <<'YAML'
apiVersion: v1
data:
  .dockerconfigjson: eyJhdXRocyI6eyJyZWdpc3RyeS5leGFtcGxlIjp7fX19
  api_key: QUtJQUlPU0ZPRE5ON0VYQU1QTEU=
  database_url: cG9zdGdyZXM6Ly9hcHA6c2VjcmV0QGRiLmxvY2FsOjU0MzIvYXBw
  token: Z2hwXzAxNkM3ZTQyRjI5MmM2OTEyRTc3MTBjODM4MzQ3QWUxNzhCNGE=
kind: Secret
metadata:
  creationTimestamp: "2026-08-12T07:51:09Z"
  name: app-credentials
  namespace: default
  resourceVersion: "184203311"
  uid: 3f2b91ce-6d4a-4f0e-9b17-2c5a7e0d8841
type: Opaque
---
# The same command's second document, as it looks AFTER the Tier-1 pass has substituted the values
# it knew. This is what the shape tier actually receives in production, and until this corpus
# existed the table had never been run at scale over its own upstream's output.
apiVersion: v1
data:
  api_key: [REDACTED:env:AWS_ACCESS_KEY_ID]
  token: [REDACTED:env:GITHUB_TOKEN]
kind: Secret
metadata:
  name: app-credentials-rotated
type: Opaque
YAML

cat > "$out/07-env-example.txt" <<'ENV'
# Copy to .env and fill in. Nothing here is a real value.
DATABASE_URL=postgres://user:changeme@localhost:5432/app_development
GITHUB_TOKEN=ghp_your_personal_access_token_here
AWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE
AWS_SECRET_ACCESS_KEY=<your-secret-access-key>
STRIPE_SECRET_KEY=sk_test_REPLACE_ME_WITH_A_REAL_KEY
SESSION_SECRET=please-generate-with-openssl-rand-hex-32
SMTP_PASSWORD=xxxxxxxxxxxxxxxxxxxxxxxx
SENTRY_DSN=${SENTRY_DSN}
API_KEY_FILE=config/credentials/api-key.json

# And the tail of `cat .env` run through the bash tool, after the Tier-1 pass: the real file, not
# the example, with the values remex already knew substituted out.
GITHUB_TOKEN=[REDACTED:env:GITHUB_TOKEN]
DATABASE_URL=postgres://app:[REDACTED:env:PGPASSWORD]@db.internal:5432/app
export OPENAI_API_KEY="[REDACTED:env:OPENAI_API_KEY]"
ENV

ls -la src/agent | head -25 > "$out/08-ls-la.txt"
cargo test -p remex --lib redact 2>&1 | tail -30 > "$out/08-cargo-test.txt"
grep -rn '\btoken\b' src/agent/turn.rs src/agent/tests.rs src/agent/config.rs \
  | head -20 > "$out/08-grep-token.txt"

cat > "$out/08-third-party-rust.txt" <<'RS'
/// NIST FIPS 203 ML-KEM-512 algorithm.
pub const ML_KEM_512: Algorithm<AlgorithmId> = Algorithm {
    id: AlgorithmId::MlKem512,
    decapsulate_key_size: ML_KEM_512_SECRET_KEY_LENGTH,
    encapsulate_key_size: ML_KEM_512_PUBLIC_KEY_LENGTH,
    ciphertext_size: ML_KEM_512_CIPHERTEXT_LENGTH,
    shared_secret_size: ML_KEM_512_SHARED_SECRET_LENGTH,
};

/// NIST FIPS 203 ML-KEM-1024 algorithm.
pub const ML_KEM_1024: Algorithm<AlgorithmId> = Algorithm {
    id: AlgorithmId::MlKem1024,
    decapsulate_key_size: ML_KEM_1024_SECRET_KEY_LENGTH,
    encapsulate_key_size: ML_KEM_1024_PUBLIC_KEY_LENGTH,
    ciphertext_size: ML_KEM_1024_CIPHERTEXT_LENGTH,
    shared_secret_size: ML_KEM_1024_SHARED_SECRET_LENGTH,
};
RS

cat > "$out/08-third-party-python.txt" <<'PY'
        >>> result = EvalResultEntry(
        ...     dataset_id="cais/hle",
        ...     task_id="default",
        ...     value=20.90,
        ...     dataset_revision="5503434ddd753f426f4b38109466949a1217c2bb",
        ...     verify_token="eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9...",
        ...     date="2025-01-15T10:30:00Z",
        ...     source_url="https://huggingface.co/datasets/cais/hle",
        ... )
    url = httpx.URL("HTTPS://jo%40email.com:a%20secret@xn--mller-kva.de:1234/pa%20th?search=ab")
    assert url == "https://jo%40email.com:a%20secret@www.example.com"
    assert url.userinfo == b"jo@email.com:a secret"
PY

printf 'sample\033[1;32m PASS\033[0m 12 tests\r\n\033[38;5;208mwarn\033[0m unused `secret`\r\n' \
  > "$out/09-pty-residue.bin"
printf 'progress \033[Kdone \xff\xfe\x80 partial-utf8 \xc3\x28 tail\r\n' >> "$out/09-pty-residue.bin"

cat > "$out/10-fetched-page-text.src.html" <<'SRCHTML'
<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="csrf-token" content="Zx9K2mQ7vT4bYnZ7rLpD8sJfH3gAcE5uQ1oI6w">
<title>Authenticating to the Widget API</title>
<link rel="preload" as="script" href="/_next/static/chunks/app-4f3a9c7b1d2e8054.js" integrity="sha384-oqVuAfXRKap7fdgcCY5uykM6R9GqQ8K7uxy9rx7HNQlGYl1kPzQho1wx4JwY8wC9">
<script nonce="rAnd0mNonceB64gg==">window.__CONFIG__={"analyticsToken":"a7Xk9pQ2mW4vT6bY8nZ0rL","apiKey":"3f9a41c8b27d4e6f8a0c","region":"eu-west-1"};</script>
</head>
<body>
<nav><a href="/docs">Docs</a> <a href="/docs/auth">Authentication</a> <a href="/pricing">Pricing</a></nav>
<h1>Authenticating to the Widget API</h1>
<p>Every request must carry a bearer token. Create one in the dashboard under
<a href="/settings/api-keys">Settings &rarr; API keys</a>; the value is shown once and stored hashed,
so rotate it if you lose it. Tokens issued before 2026-03-01 expire on 2026-09-01.</p>
<h2>Example request</h2>
<pre><code>curl https://api.widget.example/v2/widgets \
  -H "Authorization: Bearer sk-widget-8Kq2mWvT4bYnZ7rLpD8sJfH3gAcE5uQ1oI6" \
  -H "Content-Type: application/json"</code></pre>
<h2>Response headers</h2>
<table>
<tr><th>Header</th><th>Example</th></tr>
<tr><td>ETag</td><td>W/"686897696a7c876b7e1c8f2d4a5b"</td></tr>
<tr><td>X-Request-Id</td><td>01JB7K9M2QX4YV6ZC8NRT3PWDF</td></tr>
<tr><td>X-RateLimit-Remaining</td><td>4997</td></tr>
</table>
<h2>Storing the token</h2>
<p>Keep the value out of source control. The usual pattern is an environment variable:</p>
<pre><code>export WIDGET_API_TOKEN="$(pass show widget/api)"
widget-cli sync --token "$WIDGET_API_TOKEN"</code></pre>
<p>If you must inline it for a one-off script, the file to edit is
config/credentials/widget-api-key.json and nothing else.</p>
<h2>Configuration file</h2>
<pre><code>widget:
  api_key: ${WIDGET_API_KEY}
  token: your-token-here
  password: hunter2
  secret: correct-horse-battery-staple
  database_url: postgres://widget:s3cr3t-pa55w0rd@db.example:5432/app</code></pre>
<p>The webhook signature is sent as
sha256=9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08 and the callback lands on
https://example.com/callback?state=Xk92Lp&amp;token=Qx7K2mQ7vT4bYnZ7rLpD8sJfH3 before the session
begins.</p>
<h2>Errors</h2>
<p>A request with a stale credential answers <code>401 {"error":"invalid_token"}</code>. A request
with no <code>Authorization</code> header at all answers <code>403</code>.</p>
<figure>
<img src="data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
     srcset="/img/auth-flow.9f2c1ab7d4e60358.png 1x, /img/auth-flow@2x.b3e81f04c9a7d215.png 2x"
     alt="The authorization code flow, drawn as four boxes">
<figcaption>The authorization code flow.</figcaption>
</figure>
<footer><p>&copy; 2026 Widget, Inc. &middot; <a href="/legal/privacy">Privacy</a></p></footer>
</body>
</html>
SRCHTML
cat > "$out/10-fetched-page-text.txt" <<'PAGE'
HTTP 200

[Docs][1] [Authentication][2] [Pricing][3]

# Authenticating to the Widget API

Every request must carry a bearer token. Create one in the dashboard under [Settings → API keys][4];
the value is shown once and stored hashed, so rotate it if you lose it. Tokens issued before
2026-03-01 expire on 2026-09-01.

## Example request

`curl https://api.widget.example/v2/widgets \
  -H "Authorization: Bearer sk-widget-8Kq2mWvT4bYnZ7rLpD8sJfH3gAcE5uQ1oI6" \
  -H "Content-Type: application/json"`

## Response headers

─────────────────────┬────────────────────────────────
Header               │Example                         
─────────────────────┼────────────────────────────────
ETag                 │W/"686897696a7c876b7e1c8f2d4a5b"
─────────────────────┼────────────────────────────────
X-Request-Id         │01JB7K9M2QX4YV6ZC8NRT3PWDF      
─────────────────────┼────────────────────────────────
X-RateLimit-Remaining│4997                            
─────────────────────┴────────────────────────────────

## Storing the token

Keep the value out of source control. The usual pattern is an environment variable:

`export WIDGET_API_TOKEN="$(pass show widget/api)"
widget-cli sync --token "$WIDGET_API_TOKEN"`

If you must inline it for a one-off script, the file to edit is
config/credentials/widget-api-key.json and nothing else.

A database connection string takes the form postgres://USER:PASSWORD@HOST:5432/DB, as in
postgres://user:password@localhost:5432/widgets. A GitHub fine-grained token starts with
github_pat_, a classic one with ghp_.

Release archives are signed; verify them against this key:

-----BEGIN PGP PUBLIC KEY BLOCK-----

mQENBGV0c3QBCAC7VJTUt9Us8cKjMzEfYyjiWA4R4/M2bS1GB4t7NXp98C3SC6dV
=x1Yz
-----END PGP PUBLIC KEY BLOCK-----

## Configuration file

`widget:
  api_key: ${WIDGET_API_KEY}
  token: your-token-here
  password: hunter2
  secret: correct-horse-battery-staple
  database_url: postgres://widget:s3cr3t-pa55w0rd@db.example:5432/app`

The webhook signature is sent as
sha256=9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08 and the callback lands on
https://example.com/callback?state=Xk92Lp&token=Qx7K2mQ7vT4bYnZ7rLpD8sJfH3 before the session
begins.

## Errors

A request with a stale credential answers `401 {"error":"invalid_token"}`. A request with no
`Authorization` header at all answers `403`.

[The authorization code flow, drawn as four boxes] The authorization code flow.

© 2026 Widget, Inc. · [Privacy][5]

[1]: /docs
[2]: /docs/auth
[3]: /pricing
[4]: /settings/api-keys
[5]: /legal/privacy
PAGE

cat > "$out/10-fetched-json.txt" <<'APIJSON'
HTTP 200

{
  "token_type": "Bearer",
  "expires_in": 3599,
  "scope": "repo read:org gist",
  "access_token": "ghu_016C7e42F292c6912E7710c838347Ae178B4a",
  "refresh_token": "ghr_1B4a19867b21656C7e42F292c6912E7710c838347Ae178B4a19867b21656c",
  "id_token": "eyJhbGciOiJSUzI1NiIsImtpZCI6IjFlOWdkazcifQ.eyJzdWIiOiIyNDgyODk3NjEwMDEiLCJuYW1lIjoiSmFuZSBEb2UifQ.dBjftJeZ4CVPmB92K27uhbUJU1p1r_wW1gFWFOEjXk",
  "created_at": "2026-08-17T09:14:22Z"
}
{
  "access_token": "ya29.a0AfB_hK3mQ9vX2pL7wR4tN8sJ1dF6gB0cY5zE",
  "expires_in": 3599,
  "token_type": "Bearer"
}
{
  "id": 5832316,
  "node_id": "MDQ6VXNlcjU4MzIzMTY=",
  "sha": "6dcb09b5b57875f334f61aebed695e2e4193db5e",
  "url": "https://api.example.com/repos/acme/widget/commits/6dcb09b5b57875f334f61aebed695e2e4193db5e",
  "avatar_url": "https://avatars.example.com/u/5832316?v=4",
  "etag": "W/\"686897696a7c876b7e1c8f2d4a5b\"",
  "html_url": "https://example.com/acme/widget/blob/main/config/credentials/api-key.json",
  "secret_scanning": {"status": "enabled"},
  "signature": "MEUCIQDf8kSj9mQ2wV7xY4pL6nR3tZ8cB1vN5hG0aK2eS4uI9wIgX3mP7qT1yU5oW8dF2gH6jK4lZ0nB9cV3xR7tY1sA2e",
  "message": "rotate the deploy token before 2026-09-01"
}
APIJSON

echo
echo "--- drift against the checked-in corpus (informational; re-curating is a hand edit) ---"
for f in "$out"/*.txt; do
  name="$(basename "$f")"
  if grep -q "^%%% ${name%.txt}\$" "$fixtures/redaction-corpus.txt" 2>/dev/null; then
    echo "  $name: section present in the fixture"
  else
    echo "  $name: NO matching '%%% ${name%.txt}' section in the fixture"
  fi
done
if [ -f "$fixtures/redaction-corpus-pty.bin" ]; then
  if cmp -s "$out/09-pty-residue.bin" "$fixtures/redaction-corpus-pty.bin"; then
    echo "  09-pty-residue.bin: identical to the fixture sidecar"
  else
    echo "  09-pty-residue.bin: DIFFERS from $fixtures/redaction-corpus-pty.bin"
  fi
fi
echo
echo "Now diff the section bodies by hand, re-apply the '#!expect' declarations, and run:"
echo "  cargo test -p remex --test redaction_corpus"
