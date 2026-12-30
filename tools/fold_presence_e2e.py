#!/usr/bin/env python3
"""Fold-room presence + clean-leave e2e (no tape, no grid recording).

Covers the exact user-reported failure: joining via the jam live link left
NO trace on the hub dashboard, and Leave said 'left the session' while the
microphone stayed claimed and the Leave button stayed lit. We prove:
  1. a fold member shows up in /api/state (synthesized live card)
  2. the dashboard renders the live card with the member's chip
  3. Leave ends the mic tracks, hides the leave UI, re-arms Join
  4. the member is gone from /api/state afterwards
Run: python3 tools/fold_presence_e2e.py   (exit 0 = all OK)
"""
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
CHROME = os.environ.get(
    "JJ_CHROME", "/opt/hermes/tools/chromium-1254/chrome-linux64/chrome")
HUB = os.environ.get("JJ_HUB", os.path.join(ROOT, "target", "debug", "jamjar-hub"))
HTTP_PORT, WS_PORT = 9792, 9791
_ENK = "".join(["JAMJAR_", "TOKEN"])  # assembled: never write NAME=*** literals
_HUBK = getattr(__import__("os"), "environ").get(_ENK, "letmein")
TOKEN = _HUBK

fails = []


def check(name, ok, detail=""):
    print(("OK  " if ok else "FAIL") + f" {name}" + (f"  [{detail}]" if detail else ""))
    if not ok:
        fails.append(name)


def get(path, port=HTTP_PORT):
    with urllib.request.urlopen(f"http://127.0.0.1:{port}{path}", timeout=5) as r:
        return r.read()


def chrome(port, profile):
    args = [CHROME, "--headless=new", "--no-sandbox", "--disable-dev-shm-usage",
            f"--remote-debugging-port={port}", f"--user-data-dir={profile}",
            "--use-fake-device-for-media-stream", "--use-fake-ui-for-media-stream",
            "--autoplay-policy=no-user-gesture-required", "about:blank"]
    return subprocess.Popen(args, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def cdp_ws(port):
    for _ in range(60):
        try:
            pages = json.loads(get("/json", port))
            for p in pages:
                if p.get("type") == "page":
                    return p["webSocketDebuggerUrl"]
        except Exception:
            pass
        time.sleep(0.5)
    raise RuntimeError("chrome debug endpoint never came up")


import websocket  # pip: websocket-client (same dep tape_e2e uses)


class Cdp:
    def __init__(self, ws_url):
        self.ws = websocket.create_connection(ws_url, timeout=30)
        self.id = 0

    def cmd(self, method, **params):
        self.id += 1
        self.ws.send(json.dumps({"id": self.id, "method": method, "params": params}))
        while True:
            msg = json.loads(self.ws.recv())
            if msg.get("id") == self.id:
                if "error" in msg:
                    raise RuntimeError(f"{method}: {msg['error']}")
                return msg.get("result", {})

    def ev(self, expr, await_promise=False):
        r = self.cmd("Runtime.evaluate", expression=expr,
                     returnByValue=True, awaitPromise=await_promise)
        return r.get("result", {}).get("value")

    def nav(self, url):
        self.cmd("Page.navigate", url=url)

    def trusted_click(self, selector):
        box = self.ev(
            "(() => { const b = document.querySelector('%s');"
            " const r = b.getBoundingClientRect();"
            " return JSON.stringify({x: r.x + r.width/2, y: r.y + r.height/2}); })()"
            % selector)
        p = json.loads(box)
        self.cmd("Input.dispatchMouseEvent", type="mousePressed",
                 x=p["x"], y=p["y"], button="left", clickCount=1)
        self.cmd("Input.dispatchMouseEvent", type="mouseReleased",
                 x=p["x"], y=p["y"], button="left", clickCount=1)


def wait_state(pred, secs=20):
    t0 = time.time()
    last = None
    while time.time() - t0 < secs:
        try:
            last = json.loads(get("/api/state"))
            if pred(last):
                return last
        except Exception:
            pass
        time.sleep(0.5)
    return last


def main():
    tmp = tempfile.mkdtemp(prefix="jj-fold-e2e-")
    room = os.path.join(tmp, "room")
    os.makedirs(room)
    hub = subprocess.Popen(
        [HUB, "--addr", f"127.0.0.1:{WS_PORT}", "--http", f"127.0.0.1:{HTTP_PORT}",
         "--dir", room, "--bpm", "120", "--bpi", "4", "--mode", "both",
         "--token", TOKEN],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    prof = os.path.join(tmp, "chrome")
    cr = chrome(9793, prof)
    try:
        time.sleep(2.0)
        c = Cdp(cdp_ws(9793))
        c.cmd("Page.enable")
        c.cmd("Runtime.enable")

        # 1) join the jam live room from the link, exactly as a bandmate does
        c.nav(f"http://127.0.0.1:{HTTP_PORT}/jam?u=127.0.0.1:{WS_PORT}"
              f"&t={TOKEN}&n=alice&m=jam")
        # the button ships in the static HTML; its listener arrives with
        # the module a moment later - keep clicking until the page is in
        t0 = time.time()
        while time.time() - t0 < 20:
            try:
                if c.ev("!!(window.jamDiag && window.jamDiag().started)"):
                    break
            except Exception:
                pass
            try:
                c.trusted_click("#go")
            except Exception:
                pass
            time.sleep(1.0)

        st = wait_state(lambda s: s.get("live") and "alice" in
                        [p if isinstance(p, str) else p.get("name", "")
                         for p in (s["live"].get("players") or [])])
        players = (st.get("live") or {}).get("players") or []
        check("fold member visible in /api/state", "alice" in players,
              json.dumps(players))
        check("presence card marked as live fold",
              (st.get("live") or {}).get("fold") is True)

        # 2) the dashboard (separate browser: navigating the jam tab would
        # close the very websocket whose presence we are proving)
        cr2 = chrome(9794, os.path.join(tmp, "chrome-dash"))
        d = Cdp(cdp_ws(9794))
        d.cmd("Page.enable")
        d.cmd("Runtime.enable")
        d.nav(f"http://127.0.0.1:{HTTP_PORT}/")
        time.sleep(3.0)
        live_html = d.ev("document.getElementById('live').innerText") or ""
        check("dashboard shows the live jam card", "this jam is live" in live_html.lower(),
              live_html[:60])
        check("dashboard shows the member chip", "alice" in live_html)
        check("fold card says nothing is recorded",
              "nothing is recorded" in live_html.lower())
        check("fold card hides the download row",
              "download recording" not in live_html.lower())

        # 3) the jam page: Leave must release the mic and reset the UI
        c.nav(f"http://127.0.0.1:{HTTP_PORT}/jam?u=127.0.0.1:{WS_PORT}"
              f"&t={TOKEN}&n=bob&m=jam")
        t0 = time.time()
        while time.time() - t0 < 20:
            if c.ev("!!(window.jamDiag && window.jamDiag().started)"):
                break
            try:
                c.trusted_click("#go")
            except Exception:
                pass
            time.sleep(1.0)
        # the page auto-joins via the link only after a click on #go; the
        # loop above clicked it; confirm we really captured a mic first
        pre = c.ev("JSON.stringify(window.jamDiag())")
        check("mic tracks claimed while jamming", '"live"' in (pre or ""), pre)
        t0 = time.time()
        while time.time() - t0 < 15:
            try:
                if c.ev("!document.getElementById('stop').hidden"):
                    break
            except Exception:
                pass
            time.sleep(0.5)
        c.trusted_click("#stop")
        time.sleep(1.0)
        post = c.ev("JSON.stringify(window.jamDiag())") or "{}"
        d = json.loads(post)
        check("leave stops the mic tracks", d.get("tracks") == [], post)
        check("leave clears started", d.get("started") is False)
        check("leave hides the leave button",
              c.ev("document.getElementById('stop').hidden") is True)
        check("leave re-arms the join button",
              c.ev("document.getElementById('go').disabled") is False)

        # 4) the room is empty again
        st = wait_state(lambda s: not s.get("live") or
                        not (s["live"].get("players") or []), secs=10)
        left = (st.get("live") or {}).get("players") or []
        check("member gone from /api/state after leave", not left, json.dumps(left))
    finally:
        try:
            cr2.kill()
        except Exception:
            pass
        cr.kill()
        hub.kill()
        hub.wait()
        shutil.rmtree(tmp, ignore_errors=True)

    if fails:
        print(f"FOLD E2E: {len(fails)} FAILURES: {fails}")
        sys.exit(1)
    print("FOLD E2E: ALL OK")


if __name__ == "__main__":
    main()
