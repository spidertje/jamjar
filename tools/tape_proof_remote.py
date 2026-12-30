"""Production-hub proof: two headless-Chrome fold members record a real
tape against a RUNNING hub and every lane the tape feature needs must
answer: picker caption, REC handshake, JTP1 upload, dashboard card, wav
stream, bundle zip, tape page. Mirrors tools/tape_e2e.py record+serve
lanes but API-only - no disk access on the hub is needed.
Point at any hub with JJ_PROOF_BASE / JJ_PROOF_WS / JJ_PROOF_TOKEN
(unverified TLS: LAN self-signed hubs by design)."""
import json, os, ssl, time, urllib.request, zipfile, io
import websocket

BASE = os.environ.get("JJ_PROOF_BASE", "https://127.0.0.1:9444")
U = os.environ.get("JJ_PROOF_WS", "127.0.0.1%3A9443")
TOKEN = os.environ.get("JJ_PROOF_TOKEN", os.environ.get("JAMJAR_TOKEN", ""))
CTX = ssl._create_unverified_context()
CHROME = "/opt/hermes/tools/chromium-1254/chrome-linux64/chrome"

def get(path):
    return urllib.request.urlopen(BASE + path, timeout=15, context=CTX).read()

def chrome(port, profile):
    import subprocess
    args = [CHROME, "--headless=new", "--no-sandbox", "--disable-dev-shm-usage",
            "--ignore-certificate-errors", "--test-type",
            f"--remote-debugging-port={port}", f"--user-data-dir={profile}",
            "--use-fake-device-for-media-stream", "--use-fake-ui-for-media-stream",
            "--window-size=520,950", "about:blank"]
    proc = subprocess.Popen(args, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(80):
        try:
            tabs = json.load(urllib.request.urlopen(f"http://127.0.0.1:{port}/json/list", timeout=1))
            page = next(t for t in tabs if t["type"] == "page")
            ws = websocket.create_connection(page["webSocketDebuggerUrl"], timeout=30)
            break
        except Exception:
            time.sleep(0.5)
    else:
        raise RuntimeError("chrome on " + str(port))
    mid = [0]
    def cmd(method, **params):
        mid[0] += 1
        ws.send(json.dumps({"id": mid[0], "method": method, "params": params}))
        while True:
            msg = json.loads(ws.recv())
            if msg.get("id") == mid[0]:
                if "error" in msg:
                    raise RuntimeError(msg["error"])
                return msg.get("result", {})
    cmd("Page.enable"); cmd("Runtime.enable")
    return proc, cmd

def ev(cmd, expr):
    r = cmd("Runtime.evaluate", expression=expr, returnByValue=True)
    if "exceptionDetails" in r:
        ed = r["exceptionDetails"]
        return "EX:" + str(ed.get("exception", {}).get("description") or ed.get("text"))[:300]
    return r.get("result", {}).get("value")

def main():
    page = get("/jam?u=" + U + "&t=x").decode()
    assert "a tape will be kept" in page, "live hub picker does not promise a tape"
    print("1. live hub picker promises the tape: OK")
    st = json.loads(get("/api/state").decode())
    assert st.get("live_tape") is True, "live_tape not active on live hub"
    print("2. live hub live_tape=true: OK")

    members, procs = [], []
    try:
        for name, port in [("proofA", 9801), ("proofB", 9802)]:
            proc, cmd = chrome(port, f"/tmp/jjproof-prof{name}")
            procs.append(proc)
            cmd("Page.navigate", url=f"{BASE}/jam?u={U}&t={TOKEN}&n={name}&m=jam")
            time.sleep(1.5)
            ev(cmd, "document.getElementById('go').click(); 'joined'")
            time.sleep(4.0)
            members.append((name, cmd))
        for name, cmd in members:
            got = ev(cmd, "document.getElementById('rectag') !== null")
            print(f"3. {name} REC badge:", got)
            assert got, name + ": no REC badge"
        for name, cmd in members:
            print(f"4. {name} anchor:", ev(cmd, "window.jamTape.anchor()"))
            assert ev(cmd, "window.jamTape.push(150, 20)") == "sent", name + ": inject failed"
            print(f"   {name} inject: sent")
        time.sleep(2.0)
    finally:
        for p in procs:
            p.terminate()
        time.sleep(2.0)

    sess = None
    for _ in range(20):
        st = json.loads(get("/api/state").decode())
        cards = [s["name"] for s in st.get("sessions", [])]
        fresh = [c for c in cards if c.startswith("live-")]
        if fresh:
            sess = sorted(fresh)[-1]
            break
        time.sleep(1.5)
    assert sess, f"tape card never appeared on the dashboard: {cards}"
    print(f"5. dashboard card appeared: {sess}: OK")

    tj = json.loads(get(f"/api/session/{sess}").decode())
    assert tj["mode"] == "live" and len(tj["players"]) == 2, tj
    print("6. api/session live, players:",
          [f'{p["name"]}:{p["seconds"]:.1f}s' for p in tj["players"]])
    wav = get(f"/api/session/{sess}/wav/proofA/tape")
    assert wav[:4] == b"RIFF" and len(wav) > 150 * 960 * 2, len(wav)
    print(f"7. tape wav streams from live hub: {len(wav)} bytes RIFF: OK")
    zp = get(f"/bundle/{sess}")
    zf = zipfile.ZipFile(io.BytesIO(zp))
    names = sorted(zf.namelist())
    assert "stems/proofA.wav" in names and "mixdown.wav" in names and "session.json" in names, names
    print("8. bundle:", names, f"({len(zp)} bytes): OK")
    page = get(f"/tape/{sess}").decode()
    assert "tape.js" in page
    print("9. /tape/ playback page serves: OK")
    print("REMOTE PROOF AGAINST LIVE HUB: ALL OK")

main()
