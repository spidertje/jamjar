"""Live tape e2e: --live-tape hub + two headless-Chrome fold members.
Proves: picker caption swap, REC badge handshake (tape_ready), JTP1
upload over the real socket, and a placed PCM wav on the hub disk."""
import json, os, shutil, signal, subprocess, sys, time, urllib.request
import websocket

HUB, CB = "127.0.0.1", 9796
WSA = f"{HUB}:9795"
HTTP = f"http://{HUB}:9794"
TOKEN = "JJTAPEONE"
CHROME = "/opt/hermes/tools/chromium-1254/chrome-linux64/chrome"
DIR = "/tmp/jjtape-e2e"

def get(path):
    return urllib.request.urlopen(HTTP + path, timeout=10).read()

def chrome(port, profile):
    args = [CHROME, "--headless=new", "--no-sandbox", "--disable-dev-shm-usage",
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
        d = ed.get("exception", {}).get("description") or ed.get("text")
        return "EX:" + str(d)[:300]
    return r.get("result", {}).get("value")

def main():
    shutil.rmtree(DIR, ignore_errors=True)
    os.makedirs(DIR)
    hub = subprocess.Popen(
        ["/opt/data/jamjar/target/release/jamjar-hub", "--addr", WSA,
         "--http", f"{HUB}:9794", "--dir", DIR + "/room", "--token", TOKEN,
         "--mode", "both", "--live-tape", "--bpm", "120", "--bpi", "4",
         "--public-url", HTTP],
        stdout=open("/tmp/jjtape-hub.log", "wb"), stderr=subprocess.STDOUT)
    time.sleep(1.5)
    procs = []
    try:
        # 1) consent copy: the picker must not promise "nothing is recorded"
        page = get("/jam?u=1&t=x").decode()
        assert "a tape will be kept" in page, "picker caption not swapped"
        print("caption: a tape will be kept OK")
        st = json.loads(get("/api/state").decode())
        assert st.get("live_tape") is True, "api/state live_tape missing"
        print("api/state live_tape OK")

        # 2) two fold members join over the ws carrier
        members = []
        for i, (name, port) in enumerate([("taperA", 9797), ("taperB", 9798)]):
            proc, cmd = chrome(port, f"/tmp/jjtape-prof{name}")
            procs.append(proc)
            url = (f"{HTTP}/jam?u={WSA.replace(':', '%3A')}&t={TOKEN}"
                   f"&n={name}&m=jam")
            cmd("Page.navigate", url=url)
            time.sleep(1.2)
            ev(cmd, "document.getElementById('go').click(); 'joined'")
            time.sleep(4.0)
            members.append((name, cmd))

        # 3) REC badge = the hub granted the lane (full handshake in browser)
        for name, cmd in members:
            got = ev(cmd, "document.getElementById('rectag') !== null")
            print(name, "REC badge:", got)
            if not got:
                print("  st:", ev(cmd, "document.getElementById('st').textContent"))
                print("  tapeOn:", ev(cmd, "typeof tapeOn!=='undefined'?tapeOn:'?'"))
                print("  claim:", ev(cmd, "typeof tapeClaim!=='undefined'&&tapeClaim?tapeClaim.session:null"))
            assert got, f"{name}: no REC badge after join"

        # 4) feed the tape lane 3 s of real opus at +i*20 ms hub slots
        inj = "window.jamTape.push(150, 20)"
        for name, cmd in members:
            print(name, "anchor:", ev(cmd, "window.jamTape.anchor()"))
            got = ev(cmd, inj)
            print(name, "inject:", got)
            assert got == "sent", f"{name}: inject failed ({got})"
        time.sleep(2.0)

        # 5) status text honesty
        txt = ev(members[0][1], "document.getElementById('st').textContent")
        print("status:", txt)
        assert "tape" in (txt or ""), "status text does not mention the tape"
    finally:
        for p in procs:
            p.terminate()
        time.sleep(1.5)
        hub.send_signal(signal.SIGTERM)
        time.sleep(1.0)
        hub.kill()

    # 6) hub disk truth: live-<ms>/{taperA,taperB}/tape.wav
    import wave, glob
    sessions = [d for d in glob.glob(DIR + "/live-*") if os.path.isdir(d)]
    print("sessions:", sessions)
    assert len(sessions) == 1, "expected exactly one tape session"
    man = json.load(open(sessions[0] + "/session.json"))
    assert man["mode"] == "live" and man["tape"] is True, man
    ok = 0
    for name in ("taperA", "taperB"):
        p = f"{sessions[0]}/{name}/tape.wav"
        if not os.path.exists(p):
            print(name, "MISSING"); continue
        w = wave.open(p)
        n, sr, ch = w.getnframes(), w.getframerate(), w.getnchannels()
        data = w.readframes(n)
        w.close()
        import struct
        i16 = struct.unpack(f"<{n}h", data)
        peak = max(abs(s) for s in i16) if n else 0
        # the injected 150-frame tone: count loud 20 ms slots anywhere
        loud = sum(1 for i in range(0, n - 959, 960)
                   if max(abs(s) for s in i16[i:i + 960]) > 8000)
        print(f"{name}: {n} frames @ {sr} Hz ch={ch} peak={peak} loud-slots={loud} ({n/sr:.1f}s)")
        assert sr == 48000 and ch == 1, (sr, ch)
        assert n >= 150 * 960, f"{name}: too short ({n} < {150*960})"
        assert peak > 8000 and loud >= 145, f"{name}: tone missing ({peak}/{loud})"
        ok += 1
    assert ok == 2, "both members must have a tape.wav"

    # 7) serve phase: the hub replays and bundles the live session
    hub2 = subprocess.Popen(
        ["/opt/data/jamjar/target/release/jamjar-hub", "--addr", WSA,
         "--http", f"{HUB}:9794", "--dir", DIR + "/room", "--token", TOKEN,
         "--mode", "both", "--bpm", "120", "--bpi", "4",
         "--public-url", HTTP],
        stdout=open("/tmp/jjtape-hub2.log", "wb"), stderr=subprocess.STDOUT)
    try:
        time.sleep(1.2)
        sess = os.path.basename(sessions[0])
        tj = json.loads(get(f"/api/session/{sess}").decode())
        assert tj["mode"] == "live" and len(tj["players"]) == 2, tj
        assert all(p["seconds"] > 5 for p in tj["players"]), tj
        print("api/session live:", [f'{p["name"]}:{p["seconds"]:.1f}s' for p in tj["players"]])
        wav = get(f"/api/session/{sess}/wav/taperA/tape")
        assert len(wav) > 150 * 960 * 2 and wav[:4] == b"RIFF", len(wav)
        print("wav fetch:", len(wav), "bytes")
        zp = get(f"/bundle/{sess}")
        assert zp[:2] == b"PK", "bundle is not a zip"
        import io, zipfile
        zf = zipfile.ZipFile(io.BytesIO(zp))
        names = sorted(zf.namelist())
        assert "session.json" in names and "README.txt" in names, names
        assert "mixdown.wav" in names and "stems/taperA.wav" in names, names
        with wave.open(io.BytesIO(zf.read("mixdown.wav"))) as mw:
            assert mw.getnframes() >= 150 * 960, mw.getnframes()
        man2 = json.load(open(os.path.join(sessions[0], "session.json")))
        assert man2.get("mode") == "live", "bundle must not clobber the manifest"
        print("bundle:", names, f"({len(zp)} bytes); manifest intact")
        page = get(f"/tape/{sess}").decode()
        assert "tape.js" in page, "tape page missing"
        st = json.loads(get("/api/state").decode())
        cards = [s["name"] for s in st.get("sessions", [])]
        assert sess in cards, f"tape card gone from dashboard after restart: {cards}"
        print("dashboard card survives restart: OK")
    finally:
        hub2.kill()

    # 8) docker-layout simulation: the ENTRYPOINT pins --dir to a fixed dir
    # (like /data) whose parent is unusable, so tapes live INSIDE the hub
    # dir. A session placed that way must still surface on the dashboard.
    docker_dir = DIR + "/data"
    os.makedirs(docker_dir, exist_ok=True)
    shutil.copytree(sessions[0], os.path.join(docker_dir, "live-legacy"))
    hub3 = subprocess.Popen(
        ["/opt/data/jamjar/target/release/jamjar-hub", "--addr", WSA,
         "--http", f"{HUB}:9794", "--dir", docker_dir, "--token", TOKEN,
         "--mode", "both", "--bpm", "120", "--bpi", "4",
         "--public-url", HTTP],
        stdout=open("/tmp/jjtape-hub3.log", "wb"), stderr=subprocess.STDOUT)
    try:
        time.sleep(1.2)
        st = json.loads(get("/api/state").decode())
        cards = [s["name"] for s in st.get("sessions", [])]
        assert "live-legacy" in cards, f"in-dir tape invisible: {cards}"
        tj = json.loads(get("/api/session/live-legacy").decode())
        assert tj["mode"] == "live" and len(tj["players"]) == 2, tj
        wav = get("/api/session/live-legacy/wav/taperA/tape")
        assert wav[:4] == b"RIFF", len(wav)
        print("docker-layout tape visible + playable: OK")
        # the bundle must BUILD in this layout too: it writes its zip next
        # to the session; the old hub.dir.parent() rule pointed at / and
        # 500'd on the real Docker hub while everything else looked fine
        import io as _io
        import zipfile as _zip
        zp = get("/bundle/live-legacy")
        assert zp[:2] == b"PK", f"bundle not a zip: {zp[:80]!r}"
        names2 = sorted(_zip.ZipFile(_io.BytesIO(zp)).namelist())
        assert "stems/taperA.wav" in names2 and "mixdown.wav" in names2, names2
        assert "session.json" in names2 and "README.txt" in names2, names2
        print("docker-layout bundle builds:", names2, "OK")
    finally:
        hub3.kill()
    print("LIVE TAPE E2E: ALL OK")

if __name__ == "__main__":
    main()
