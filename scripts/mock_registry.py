"""Mock OCI registry mimicking Docker Hub's flow, for testing `kedge pull`.

- 401 + Bearer challenge until a token is presented
- token endpoint checks scope/service
- tag resolves to a multi-arch index (arm64, amd64, attestation)
- blobs redirect to a "CDN" that rejects requests carrying Authorization
- 3 layers: gzip base rootfs, gzip extras, plain-tar layer with whiteouts
- private/app needs a login (alice / hunter2); /v2/ answers the login check
- --basic: plain Basic auth on every request, like registry:2 with htpasswd
- --port N, --repos a,b: serve the same image under other names (mirrors)
- blobs support Range requests; --no-range ignores them, like some registries
- --flaky: the first response for each blob or part stops halfway

    python3 scripts/mock_registry.py mini.tar.gz [--port 5000] [--basic] [--repos test/app,private/app]
"""
import argparse, base64, gzip, hashlib, io, json, sys, tarfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlparse, parse_qs

ap = argparse.ArgumentParser()
ap.add_argument("rootfs")
ap.add_argument("--port", type=int, default=5000)
ap.add_argument("--basic", action="store_true")
ap.add_argument("--repos", default="test/app,private/app")
ap.add_argument("--no-range", action="store_true")
ap.add_argument("--flaky", action="store_true")
args = ap.parse_args()
interrupted = set()  # --flaky: blobs and parts already cut short once
PORT = args.port
REPOS = args.repos.split(",")
USER, PASSWORD = "alice", "hunter2"
BASIC = "Basic " + base64.b64encode(f"{USER}:{PASSWORD}".encode()).decode()
ANON_TOKEN, USER_TOKEN = "anon-token", "alice-token"
blobs = {}

def add_blob(data):
    d = "sha256:" + hashlib.sha256(data).hexdigest()
    blobs[d] = data
    return d

def tar_bytes(files, gz):
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w") as t:
        for name, content, mode in files:
            info = tarfile.TarInfo(name)
            if content is None:
                info.type = tarfile.DIRTYPE
                info.mode = 0o755
                t.addfile(info)
            else:
                info.size = len(content)
                info.mode = mode
                t.addfile(info, io.BytesIO(content))
    raw = buf.getvalue()
    return gzip.compress(raw) if gz else raw

base = open(args.rootfs, "rb").read()  # mini.tar.gz
extras = tar_bytes([
    ("etc/removeme", b"should be deleted by a whiteout\n", 0o644),
    ("opaque", None, 0),
    ("opaque/a", b"a\n", 0o644),
    ("opaque/b", b"b\n", 0o644),
], gz=True)
top = tar_bytes([
    ("etc/.wh.removeme", b"", 0o644),
    ("opaque/.wh..wh..opq", b"", 0o644),
    ("opaque/c", b"c\n", 0o644),
    ("app", None, 0),
    ("app/hello.sh", b'echo "$GREETING from a pulled image! args: $*  cwd: $(pwd)"\nls /opaque; ls /etc | grep -c removeme\n', 0o755),
], gz=False)

layers = [(base, "application/vnd.oci.image.layer.v1.tar+gzip"),
          (extras, "application/vnd.oci.image.layer.v1.tar+gzip"),
          (top, "application/vnd.oci.image.layer.v1.tar")]
config = json.dumps({"architecture": "amd64", "os": "linux", "config": {
    "Env": ["PATH=/bin", "GREETING=Hello"],
    "Entrypoint": ["/bin/bash", "/app/hello.sh"], "Cmd": ["default-arg"], "WorkingDir": "/app"}}).encode()
cfg_d = add_blob(config)
manifest = json.dumps({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json",
    "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": cfg_d, "size": len(config)},
    "layers": [{"mediaType": mt, "digest": add_blob(b), "size": len(b)} for b, mt in layers]}).encode()
man_d = add_blob(manifest)
bogus = add_blob(b'{"schemaVersion":2,"config":{},"layers":[]}')
index = json.dumps({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.index.v1+json", "manifests": [
    {"digest": bogus, "platform": {"os": "linux", "architecture": "arm64"}},
    {"digest": bogus, "platform": {"os": "unknown", "architecture": "unknown"}},
    {"digest": man_d, "platform": {"os": "linux", "architecture": "amd64"}},
]}).encode()

class H(BaseHTTPRequestHandler):
    def log_message(self, fmt, *a):
        sys.stderr.write("[registry] " + (fmt % a) + "\n")

    def send(self, code, body=b"", ctype="application/json", headers=()):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        for k, v in headers:
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(body)

    def send_blob(self, digest):
        data, code, rng = blobs[digest], 200, self.headers.get("Range")
        if rng and not args.no_range:
            start, end = rng.removeprefix("bytes=").split("-")
            data, code = data[int(start):int(end) + 1], 206
        if args.flaky and len(data) > 1 << 20 and (digest, rng) not in interrupted:
            interrupted.add((digest, rng))
            self.send_response(code)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data[:len(data) // 2])
            self.close_connection = True
            return
        self.send(code, data, "application/octet-stream")

    def challenge(self):
        if args.basic:
            hdr = 'Basic realm="mock"'
        else:
            hdr = f'Bearer realm="http://127.0.0.1:{PORT}/token",service="mock"'
        return self.send(401, b'{"errors":[{"code":"UNAUTHORIZED"}]}', headers=[("WWW-Authenticate", hdr)])

    def allowed(self, repo):
        auth = self.headers.get("Authorization")
        if args.basic:
            return auth == BASIC
        if repo.startswith("private/"):
            return auth == f"Bearer {USER_TOKEN}"
        return auth in (f"Bearer {ANON_TOKEN}", f"Bearer {USER_TOKEN}")

    def do_GET(self):
        u = urlparse(self.path)
        if u.path == "/token":
            q = parse_qs(u.query)
            if q.get("service") != ["mock"]:
                return self.send(400, b'{"error":"bad service"}')
            auth = self.headers.get("Authorization")
            if auth is not None and auth != BASIC:
                return self.send(401, b'{"details":"incorrect username or password"}')
            scope = q.get("scope", [None])[0]
            if scope is None:  # login check
                if auth != BASIC:
                    return self.send(401, b'{"details":"login required"}')
                return self.send(200, json.dumps({"token": USER_TOKEN}).encode())
            repo = scope.removeprefix("repository:").removesuffix(":pull")
            if repo not in REPOS:
                return self.send(400, b'{"error":"bad scope"}')
            if repo.startswith("private/") and auth != BASIC:
                return self.send(401, b'{"details":"access denied"}')
            return self.send(200, json.dumps({"token": USER_TOKEN if auth else ANON_TOKEN}).encode())
        if u.path.startswith("/cdn/"):
            if self.headers.get("Authorization"):
                return self.send(400, b"CDN: unexpected Authorization header")
            return self.send_blob(u.path[5:])
        if u.path == "/v2/":
            if self.headers.get("Authorization") in (BASIC, f"Bearer {USER_TOKEN}"):
                return self.send(200, b"{}")
            return self.challenge()
        repo = next((r for r in REPOS if u.path.startswith(f"/v2/{r}/")), None)
        if repo is None:
            return self.send(404)
        if not self.allowed(repo):
            return self.challenge()
        rest = u.path[len(f"/v2/{repo}/"):]
        if rest == "manifests/latest":
            return self.send(200, index, "application/vnd.oci.image.index.v1+json")
        if rest.startswith("manifests/sha256:") and rest[10:] in blobs:
            return self.send(200, blobs[rest[10:]], "application/vnd.oci.image.manifest.v1+json")
        if rest.startswith("blobs/") and rest[6:] in blobs:
            if args.basic:
                return self.send_blob(rest[6:])
            return self.send(307, headers=[("Location", f"http://127.0.0.1:{PORT}/cdn/{rest[6:]}")])
        self.send(404)

ThreadingHTTPServer(("127.0.0.1", PORT), H).serve_forever()
