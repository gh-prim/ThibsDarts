"""Service caméras du Pi 5 : possède les caméras, sert l'aperçu en MJPEG sur HTTP (port 8081)
et publie le statut retenu thibsdarts/cam/status. Pendant une partie, les caméras calibrées restent
ouvertes et detector.py y cherche les fléchettes (publiées sur thibsdarts/cam/dart).

Les caméras sont cherchées dans /dev/v4l toutes les quelques secondes : on peut les débrancher
et les rebrancher sur n'importe quel port. Elles sont reconnues à leur vue (identity.py), pas
à leur port. Une caméra ne reste ouverte que si quelqu'un la regarde (ou le temps de la reconnaître).
"""

import glob
import json
import os
import re
import socket
import subprocess
import sys
import threading
import time
import uuid
from urllib.parse import parse_qs
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import cv2

import detector
import identity
import learning
import traces
import debugmode

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "..", "simulator"))
from dartlink import (  # noqa: E402
    DART_TOPIC, MQTT_HOST, MQTT_PORT, STATE_TOPIC, STATUS_TOPIC, TAKEOUT_TOPIC, TURN_TOPIC, VERSION,
    dart_at, dart_message, new_client, segment_name,
)

PORT = int(os.environ.get("CAM_HTTP_PORT", "8081"))
DATA_DIR = os.environ.get("DARTOS_DATA", "/data/thibsdarts")
IDLE = 10
PREVIEW_SIZE = (640, 360)
PREVIEW_FPS = 12
# Une vue est reprise pour la reconnaissance au branchement, puis toutes les 30 s pendant l'aperçu.
VIEW_EVERY = 30
PROBE_SECONDS = 8  # caméra ouverte le temps de la reconnaître (lent au démarrage du Pi 5)
RETRY_EVERY = 10  # caméra pas reconnue : nouvel essai toutes les 10 s
MOTION_TOPIC = "thibsdarts/cam/motion"
CMD_TOPIC = "thibsdarts/cam/cmd"
# Le vidéoprojecteur annonce ses animations : la détection attend que l'image redevienne fixe,
# plus le temps que l'exposition des caméras se recale.
LIGHT_TOPIC = "thibsdarts/projector/light"
LIGHT_SETTLE_MS = int(os.environ.get("LIGHT_SETTLE_MS", "300"))
# DARTOS_DRY_POWER=1 : on note la demande d'extinction sans éteindre (tests).
DRY_POWER = os.environ.get("DARTOS_DRY_POWER") == "1"
# Une caméra en bas (6 h), les deux autres à un tiers du tour de chaque côté (10 h et 2 h).
PRESET_NAMES = ["Bas", "Haut gauche", "Haut droite"]
# Cadence de la détection (les caméras donnent 30 images/s). L'immobilité est jugée sur une durée
# (VISION_CALM_MS, voir detector.py), donc changer la cadence ne change pas sa fiabilité.
# 15 par défaut : à 30, un Pi 4 sature (3 caméras + Chromium du vidéoprojecteur), les images
# s'empilent et le score arrive 4 à 5 s après l'impact.
DETECT_FPS = float(os.environ.get("VISION_DETECT_FPS", "15"))
# Mode test de la page /calib : détection active sans partie, pendant 10 min.
TEST_DURATION = 600


def lag_test(rounds=3):
    """Retard des caméras : la page du projecteur passe au noir (puis revient) à un instant connu,
    on mesure quand chaque caméra le voit arriver dans Python. Compte aussi l'affichage de Chromium
    et du projecteur (quelques dizaines de ms)."""
    ps = sys.modules.get("projector_server")
    if ps is None:
        return {"error": "projecteur absent"}
    hub = ps.hub
    prev = hub.last.get("debug")
    prev_data = json.loads(prev.decode().split("data: ", 1)[1]) if prev else {"on": False, "projector": True}
    cams = [c for c in registry.ordered() if c.plugged]
    for c in cams:
        c.touch()
    time.sleep(1.0)

    def level(c):
        f = c.frame
        if f is None:
            return None
        h, w = f.shape[:2]
        return float(cv2.cvtColor(cv2.resize(f[h // 4:3 * h // 4, w // 4:3 * w // 4], (64, 36)), cv2.COLOR_BGR2GRAY).mean())

    out = {c.label or c.id: [] for c in cams}
    try:
        for r in range(rounds * 2):
            dark = r % 2 == 0
            base = {c: level(c) for c in cams}
            seen = {c: c.frame_seq for c in cams}
            t0 = time.monotonic()
            hub.send("debug", dict(prev_data, projector=not dark))
            found = {}
            while len(found) < len(cams) and time.monotonic() - t0 < 3.0:
                for c in cams:
                    if c in found or c.frame_seq == seen[c]:
                        continue
                    seen[c] = c.frame_seq
                    v, b = level(c), base[c]
                    if v is not None and b is not None and abs(v - b) > max(8.0, 0.12 * b):
                        found[c] = round((getattr(c, "frame_t", time.monotonic()) - t0) * 1000)
                time.sleep(0.003)
            for c in cams:
                out[c.label or c.id].append({"noir" if dark else "retour": found.get(c)})
            time.sleep(1.5)
    finally:
        hub.send("debug", prev_data, keep=True)
    return {"cams": out, "fps": {c.label or c.id: round(c.fps, 1) for c in cams}}


class Camera:
    def __init__(self, cid, path):
        self.id, self.path = cid, path
        self.jpeg = None
        self.seq = 0
        self.fps = 0.0
        self.size = None
        self.error = None
        self.last_use = 0.0
        self.probe_until = 0.0
        self.probed = 0.0
        self.motion = 0.0
        self.view = None  # (image grise, features) pour la reconnaissance
        self.view_time = 0.0
        self.label = None
        self.match = 0
        self.frame = None  # dernière image pleine résolution (BGR)
        self.frame_seq = 0
        self.opened = 0
        self.cond = threading.Condition()
        self.thread = None

    @property
    def plugged(self):
        return os.path.exists(self.path)

    @property
    def streaming(self):
        return self.thread is not None and self.thread.is_alive()

    def _start(self):
        if not self.streaming:
            self.thread = threading.Thread(target=self._run, daemon=True)
            self.thread.start()

    def touch(self):
        """Un client regarde : démarre la capture si besoin."""
        with self.cond:
            self.last_use = time.monotonic()
            self._start()

    def probe(self):
        """Ouvre la caméra quelques secondes, le temps de prendre une vue pour la reconnaître."""
        with self.cond:
            self.view_time = 0.0
            self.probed = time.monotonic()
            self.probe_until = self.probed + PROBE_SECONDS
            self._start()

    def wait_frame(self, after, timeout=3.0):
        with self.cond:
            self.cond.wait_for(lambda: self.seq != after and self.jpeg is not None, timeout)
            return self.seq, self.jpeg

    def wait_view(self, timeout=6.0):
        with self.cond:
            self.cond.wait_for(lambda: self.view is not None and self.view_time > 0, timeout)
            return self.view

    def _run(self):
        cap = cv2.VideoCapture(self.path, cv2.CAP_V4L2)
        cap.set(cv2.CAP_PROP_FOURCC, cv2.VideoWriter_fourcc(*"MJPG"))
        cap.set(cv2.CAP_PROP_FRAME_WIDTH, 1280)
        cap.set(cv2.CAP_PROP_FRAME_HEIGHT, 720)
        cap.set(cv2.CAP_PROP_FPS, 30)
        if not cap.isOpened():
            self.error = "ouverture impossible"
            return
        self.error = None
        frames, opened, t0, last_preview, prev = 0, 0, time.monotonic(), 0.0, None
        try:
            while True:
                now = time.monotonic()
                if now - self.last_use >= IDLE and now >= self.probe_until:
                    break
                ok, frame = cap.read()
                if not ok:
                    self.error = "lecture impossible"
                    break
                now = time.monotonic()
                frames += 1
                opened += 1
                self.frame, self.frame_seq, self.opened, self.frame_t = frame, self.frame_seq + 1, opened, now
                if now - t0 >= 1:
                    self.fps, frames, t0 = frames / (now - t0), 0, now
                self.size = (frame.shape[1], frame.shape[0])
                if now - last_preview < 1 / PREVIEW_FPS:
                    continue
                last_preview = now
                small = cv2.resize(frame, PREVIEW_SIZE, interpolation=cv2.INTER_AREA)
                prev = self._update_motion(small, prev)
                # Vue pour la reconnaissance, une fois l'exposition stabilisée.
                if opened > 20 and now - self.view_time > VIEW_EVERY and not self.moving:
                    gray = cv2.cvtColor(small, cv2.COLOR_BGR2GRAY)
                    with self.cond:
                        self.view, self.view_time = (gray, identity.features(gray)), now
                        self.cond.notify_all()
                    registry.reassign()
                ok, buf = cv2.imencode(".jpg", small, [cv2.IMWRITE_JPEG_QUALITY, 70])
                if ok:
                    with self.cond:
                        self.jpeg = buf.tobytes()
                        self.seq += 1
                        self.cond.notify_all()
        finally:
            cap.release()
            self.fps, self.size, self.frame, self.opened = 0.0, None, None, 0
            self._set_motion(0.0)

    def _update_motion(self, small, prev):
        """Part de l'image qui a bougé depuis l'aperçu précédent (main passée devant, par exemple)."""
        gray = cv2.GaussianBlur(cv2.cvtColor(cv2.resize(small, (160, 90)), cv2.COLOR_BGR2GRAY), (5, 5), 0)
        if prev is not None:
            moved = cv2.threshold(cv2.absdiff(gray, prev), 25, 255, cv2.THRESH_BINARY)[1]
            self._set_motion(cv2.countNonZero(moved) / moved.size)
        return gray

    @property
    def moving(self):
        return self.motion > 0.03

    def _set_motion(self, value):
        was = self.moving
        self.motion = value
        if was != self.moving:
            registry.publish_motion()

    @property
    def ready(self):
        """Image pleine résolution disponible, exposition stabilisée."""
        return self.frame is not None and self.opened > 30

    def status(self):
        return {
            "id": self.id,
            "label": self.label,
            "calibrated": registry.calibs.get(self.label) is not None,
            "calib": registry.calibs.get(self.label).to_json() if registry.calibs.get(self.label) else None,
            "error_px": round(registry.calibs.get(self.label).error(), 1) if registry.calibs.get(self.label) else None,
            "recognized": self.label is not None,
            "match": self.match,
            "motion": round(self.motion, 3),
            "moving": self.moving,
            "online": self.plugged and self.error is None,
            "streaming": self.streaming,
            "fps": round(self.fps, 1),
            "width": self.size[0] if self.size else None,
            "height": self.size[1] if self.size else None,
            "error": self.error,
        }


class Registry:
    """Caméras branchées (par chemin /dev/v4l), noms reconnus, MQTT."""

    def __init__(self):
        self.cams = {}
        self.lock = threading.RLock()
        self.refs = None
        self.calibs = None
        self.client = None
        self.playing = False
        self.test_until = 0.0
        self.light_until = 0  # ms epoch : animation du projecteur en cours jusque-là
        self.rebase = False  # l'image projetée a changé pour de bon : nouveau fond après la pause
        self.events = []  # dernières fléchettes et retraits, pour la page /calib
        self.debug = None  # debugmode.DebugMode, créé au démarrage
        self.detector = detector.Detector(self.on_dart, self.on_takeout, log=self.log)

    def log(self, m):
        print(m, flush=True)
        ctx = self.detector.ctx
        if self.debug and self.debug.on and ctx:
            self.debug.capture(m, ctx["frames"], {"change": ctx["change"]})

    def _now_frames(self):
        cams = [c for c in self.ordered() if c.plugged]
        for cam in cams:
            cam.touch()  # hors partie, les caméras dorment : on les réveille le temps d'une image
        for cam in cams:
            if cam.frame is None:
                cam.wait_frame(cam.seq, timeout=3.0)
        frames = {}
        for cam in cams:
            frame = cam.frame if cam.plugged else None
            if frame is not None:
                frames[cam.label] = cv2.cvtColor(frame, cv2.COLOR_BGR2GRAY)
        return frames

    def mark(self, d=None):
        """Bouton Signaler du hub (mode Debug) : images du moment de chaque caméra."""
        d = d if isinstance(d, dict) else {}
        print("debug : signalé depuis le hub", flush=True)
        self.debug.capture("signalé depuis le hub", self._now_frames(),
                           {"game": d.get("game"), "derniers": self.events[-5:]}, kind="SIGNALE")

    def truth(self, d):
        """Vérité donnée sur le hub en mode Debug : rangée avec les photos de la fléchette détectée
        (trace), ou celles du moment pour une fléchette que les caméras n'ont pas vue."""
        kind = str(d.get("kind", "?"))
        text = {"correction": f"correction : détectée {d.get('detected')}, en vrai {d.get('real')}",
                "fantome": f"fantôme : {d.get('detected')} détectée alors que rien n'a été tiré",
                "manuelle": f"pas détectée : {d.get('real')} posée à la main"}.get(kind, f"vérité {kind}")
        print(f"debug : {text}", flush=True)
        frames = {}
        tid = d.get("trace")
        if tid and re.fullmatch(r"[0-9a-f-]{36}", str(tid)):
            tdir = os.path.join(self.traces.dir, tid)
            for name in ("Bas", "Haut gauche", "Haut droite"):
                s = traces.slug(name)
                a, b = (cv2.imread(os.path.join(tdir, f"{s}-{k}.jpg"), cv2.IMREAD_GRAYSCALE) for k in ("avant", "apres"))
                if a is not None and b is not None:
                    frames[name] = (a, b)
        if not frames:
            frames = self._now_frames()
        self.debug.capture(text, frames, {"verite": d, "derniers": self.events[-5:]}, kind=f"verite-{kind}")

    @property
    def mode(self):
        return "vision" if self.calibs and self.calibs.cals else "sim"

    @property
    def detecting(self):
        return self.mode == "vision" and (self.playing or time.monotonic() < self.test_until)

    def segment(self, x, y):
        return segment_name(*dart_at(x, y, self.calibs.rings()))

    def on_dart(self, x, y, info):
        n, m = dart_at(x, y, self.calibs.rings())
        dart_id = str(uuid.uuid4())
        delay = info.get("delay_ms")
        took = f" en {delay} ms" if delay is not None else ""
        print(f"fléchette {segment_name(n, m)} ({x:.1f}, {y:.1f}) vue par {', '.join(info['cams'])}{took}", flush=True)
        self._event({"type": "dart", "id": dart_id, "segment": segment_name(n, m), "x": round(x, 1),
                     "y": round(y, 1), "cams": info["cams"], "delay_ms": delay})
        if self.client:
            self.client.publish(DART_TOPIC, dart_message(n, m, x, y, source="vision", dart_id=dart_id), qos=1)
        self.traces.save(dart_id, info)
        self.learner.add(dart_id, info["obs"], x, y)
        if self.debug and self.debug.on:
            seen = {o["cam"]: {"tip": [round(float(v), 1) for v in o["tip"]], "area": int(o.get("area", 0)),
                               "length": round(float(o.get("length", 0)), 1)} for o in info["obs"]}
            self.debug.capture(f"fléchette {segment_name(n, m)} ({x:.1f}, {y:.1f}) vue par {', '.join(info['cams'])}",
                               info["frames"], {"id": dart_id, "delay_ms": delay, "change": {k: round(float(v), 4) for k, v in info["change"].items()},
                                                "why": info.get("why"), "obs": seen}, kind="flechette")

    def correct(self, dart_id, number, multiplier, x=None, y=None):
        """Correction venue du Pi 4 : exemple juste pour l'apprentissage, modèle refait et validé."""
        result = self.learner.correct(dart_id, segment_name(number, multiplier), x, y)
        self.detector.model = None if self.learner.model.empty else self.learner.model
        return result

    def cancel(self, dart_id, reason, game=None):
        """Fléchette annulée sur le hub : sortie de l'apprentissage ; un coup fantôme garde sa trace."""
        found = self.learner.cancel(dart_id, reason) is not None
        ghost = None
        if reason == "fantome":
            ghost = self.traces.keep_ghost(dart_id, {"game": game} if game else {})
            print(f"coup fantôme signalé : {ghost['segment'] if ghost else dart_id}", flush=True)
            self._event({"type": "fantome", "id": dart_id})
        if not found and ghost is None:
            return None
        return {"id": dart_id, "reason": reason, "kept": ghost is not None}

    def on_takeout(self):
        self._event({"type": "takeout"})
        if self.client:
            self.client.publish(TAKEOUT_TOPIC, json.dumps({"ts": int(time.time() * 1000)}), qos=1)

    def _event(self, e):
        e["ts"] = int(time.time() * 1000)
        self.events = (self.events + [e])[-20:]

    def detect_loop(self):
        """Lit les caméras calibrées à DETECT_FPS images/s et les passe au détecteur."""
        was, seen, tick = False, {}, time.monotonic()
        while True:
            # Cadence fixe (le temps de calcul est compté dedans), sans dépasser celle des caméras.
            tick = max(tick + 1 / DETECT_FPS, time.monotonic())
            time.sleep(max(0.0, tick - time.monotonic()))
            if not self.detecting:
                if was:
                    self.detector.reset()
                was = False
                continue
            if not was:
                self.detector.reset()
                was = True
            if time.time() * 1000 < self.light_until + LIGHT_SETTLE_MS:
                # Image projetée en mouvement : on ne regarde pas, le fond reste celui d'avant.
                continue
            if self.rebase:
                self.rebase = False
                self.detector.reset()
                continue
            frames, cals, fresh = {}, {}, False
            for cam in self.ordered():
                cal = self.calibs.get(cam.label)
                if cal is None or not cam.plugged:
                    continue
                cam.touch()
                frame, seq = cam.frame, cam.frame_seq
                if not cam.ready or frame is None:
                    continue
                fresh = fresh or seen.get(cam.label) != seq
                seen[cam.label] = seq
                gray = cv2.cvtColor(frame, cv2.COLOR_BGR2GRAY)
                if (gray.shape[1], gray.shape[0]) != cal.size:
                    gray = cv2.resize(gray, cal.size)
                frames[cam.label], cals[cam.label] = gray, cal
            if frames and fresh:
                try:
                    self.detector.step(frames, cals, time.monotonic())
                except cv2.error as e:
                    print(f"détection : {e}", flush=True)

    def ordered(self):
        with self.lock:
            return sorted(self.cams.values(), key=lambda c: c.id)

    def get(self, cid):
        with self.lock:
            return self.cams.get(cid)

    def scan(self):
        """Ajoute les caméras branchées, retire celles qui ont disparu."""
        # Le noyau crée deux liens par caméra (usb- et usbv2-) : un seul suffit.
        paths = sorted(p for p in glob.glob("/dev/v4l/by-path/*-usb-*-video-index0"))
        changed = False
        with self.lock:
            for p in paths:
                cid = camera_id(p)
                if cid not in self.cams:
                    cam = Camera(cid, p)
                    self.cams[cid] = cam
                    cam.probe()
                    changed = True
            for cid, cam in list(self.cams.items()):
                if not cam.plugged and not cam.streaming:
                    del self.cams[cid]
                    changed = True
        if changed:
            self.reassign()

    def retry_unknown(self):
        """Caméra branchée mais pas reconnue (démarrage lent, exposition pas stable, erreur) : on réessaie.
        Sans ça, il fallait ouvrir Réglages > Caméras pour que la détection démarre."""
        if not self.refs or not self.refs.refs:
            return
        now = time.monotonic()
        with self.lock:
            cams = list(self.cams.values())
        named = {c.label for c in cams if c.label}
        if all(n in named for n in self.refs.names()):
            return
        for c in cams:
            if c.label is None and c.plugged and not c.streaming and now - c.probed >= RETRY_EVERY:
                print(f"caméra {c.id} pas reconnue{f' ({c.error})' if c.error else ''} : nouvel essai", flush=True)
                c.probe()

    def reassign(self):
        with self.lock:
            views = {c.id: c.view[1] for c in self.cams.values() if c.view}
            result = identity.assign(views, self.refs.features()) if views and self.refs.refs else {}
            for c in self.cams.values():
                c.label, c.match = result.get(c.id, (None, 0))
        self.publish_status("online")

    def rename(self, cam, name):
        """Nomme la caméra d'après sa vue actuelle. Vide : oublie son nom."""
        view = cam.view if cam.view_time and time.monotonic() - cam.view_time < 5 else None
        if view is None:
            cam.probe()
            view = cam.wait_view()
        with self.lock:
            old = cam.label
            if old and old != name:
                self.refs.remove(old)
            if name and view is not None:
                self.refs.set(name, view[0])
        self.reassign()
        return view is not None or not name

    def status(self, state):
        return json.dumps({
            "state": state,
            "mode": self.mode,
            "detecting": self.detecting,
            "version": VERSION,
            "preview": base_url(),
            "cams": {c.id: c.label for c in self.ordered()},
            "health": health(),
        }, ensure_ascii=False)

    def publish_status(self, state):
        if self.client:
            self.client.publish(STATUS_TOPIC, self.status(state), qos=1, retain=True)

    def publish_motion(self):
        if self.client:
            self.client.publish(MOTION_TOPIC, json.dumps({c.id: c.moving for c in self.ordered()}), qos=0)


def health():
    """Température du Pi 5 et alertes d'alimentation (vcgencmd get_throttled)."""
    out = {}
    try:
        with open("/sys/class/thermal/thermal_zone0/temp") as f:
            out["temp"] = round(int(f.read()) / 1000, 1)
    except (OSError, ValueError):
        pass
    try:
        flags = int(subprocess.run(["vcgencmd", "get_throttled"], capture_output=True, text=True, timeout=2)
                    .stdout.strip().split("=")[1], 16)
        out["undervoltage"] = bool(flags & 0x1)
        out["throttled"] = bool(flags & 0x6)
        out["undervoltageSinceBoot"] = bool(flags & 0x10000)
    except (OSError, ValueError, IndexError, subprocess.SubprocessError):
        pass
    return out


def camera_id(path):
    """Identifiant court de la prise (ex. "0-2"), pour les adresses de flux. Pas un nom de caméra."""
    m = re.search(r"xhci-hcd\.(\d+)-usb-0:([\d.]+):", path)
    return f"{m.group(1)}-{m.group(2)}" if m else re.sub(r"\W+", "-", os.path.basename(path))


registry = Registry()


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def _send(self, code, body, ctype="application/json"):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("Access-Control-Allow-Origin", "*")
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        path = self.path.split("?")[0]
        if path in ("/", "/calib"):
            with open(os.path.join(os.path.dirname(__file__), "calib.html"), "rb") as f:
                return self._send(200, f.read(), "text/html; charset=utf-8")
        if path == "/detect":
            return self._send(200, json.dumps(detect_status(), ensure_ascii=False).encode())
        if path == "/lagtest":
            return self._send(200, json.dumps(lag_test(), ensure_ascii=False).encode())
        if path == "/status":
            body = {
                "version": VERSION,
                "preview": base_url(),
                "presets": PRESET_NAMES,
                "known": registry.refs.names,
                "cams": [c.status() for c in registry.ordered()],
            }
            return self._send(200, json.dumps(body, ensure_ascii=False).encode())
        parts = path.strip("/").split("/")
        query = {k: v[-1] for k, v in parse_qs(self.path.partition("?")[2]).items()}
        if parts == ["traces"]:
            return self._send(200, json.dumps(registry.traces.list(), ensure_ascii=False).encode())
        # GET /fantomes : coups fantômes signalés depuis le hub (le plus récent en premier).
        if parts == ["fantomes"]:
            lines = []
            try:
                with open(os.path.join(DATA_DIR, "fantomes.jsonl")) as f:
                    lines = [json.loads(x) for x in f if x.strip()]
            except (OSError, ValueError):
                pass
            return self._send(200, json.dumps(lines[::-1][:200], ensure_ascii=False).encode())
        if parts == ["learning"]:
            return self._send(200, json.dumps(registry.learner.stats(), ensure_ascii=False).encode())
        # GET /trace/<id> : mesures de chaque caméra pour cette fléchette.
        if len(parts) == 2 and parts[0] == "trace":
            t = registry.traces.get(parts[1])
            if t is None:
                return self._send(404, b'{"error": "trace introuvable"}')
            return self._send(200, json.dumps(t, ensure_ascii=False).encode())
        # GET /trace/<id>/<camera>.jpg?view=avant&overlay=0&zoom=1 : image de la caméra, overlay dessiné à la demande.
        if len(parts) == 3 and parts[0] == "trace" and parts[2].endswith(".jpg"):
            t = registry.traces.get(parts[1])
            want = parts[2][:-4]
            name = next((n for n in (t or {}).get("cams", {}) if traces.slug(n) == want), None)
            jpg = name and registry.traces.image(
                parts[1], name, registry.calibs.get(name), view=query.get("view", "apres"),
                overlay=query.get("overlay", "1") != "0", zoom=query.get("zoom") == "1")
            if not jpg:
                return self._send(404, b'{"error": "image introuvable"}')
            return self._send(200, jpg, "image/jpeg")
        if len(parts) == 2 and parts[0] == "cam":
            cid, _, ext = parts[1].partition(".")
            cam = registry.get(cid)
            if cam and ext == "jpg":
                return self._snapshot(cam)
            if cam and ext == "mjpg":
                return self._stream(cam)
        if len(parts) == 3 and parts[0] == "cam" and parts[2] in ("full.jpg", "calib.jpg"):
            cam = registry.get(parts[1])
            if cam:
                return self._full(cam, overlay=parts[2] == "calib.jpg")
        self._send(404, b'{"error": "introuvable"}')

    def _body(self):
        body = json.loads(read_body(self) or b"{}")
        if not isinstance(body, dict):
            raise ValueError
        return body

    def do_POST(self):
        parts = self.path.split("?")[0].strip("/").split("/")
        # POST /detect {"test": true} : détection active 10 min sans partie (page /calib).
        if parts == ["detect"]:
            try:
                on = bool(self._body().get("test"))
            except ValueError:
                return self._send(400, b'{"error": "json"}')
            registry.test_until = time.monotonic() + TEST_DURATION if on else 0.0
            registry.publish_status("online")
            return self._send(200, json.dumps(detect_status(), ensure_ascii=False).encode())
        # POST /trace/<id>/correct {"number", "multiplier", "x", "y"} : vraie fléchette (x, y si touchée sur la cible).
        if len(parts) == 3 and parts[0] == "trace" and parts[2] == "correct":
            try:
                b = self._body()
                n, m = int(b["number"]), int(b["multiplier"])
                x = float(b["x"]) if b.get("x") is not None else None
                y = float(b["y"]) if b.get("y") is not None else None
            except (ValueError, KeyError, TypeError):
                return self._send(400, b'{"error": "correction"}')
            result = registry.correct(parts[1], n, m, x, y)
            if result is None:
                return self._send(404, b'{"error": "fl\xc3\xa9chette inconnue"}')
            return self._send(200, json.dumps(result, ensure_ascii=False).encode())
        # POST /trace/<id>/cancel {"reason": "fantome" | "annulation", "game"?} : fléchette annulée sur le hub.
        if len(parts) == 3 and parts[0] == "trace" and parts[2] == "cancel":
            try:
                b = self._body()
                reason = str(b.get("reason") or "annulation")
                game = b.get("game")
            except ValueError:
                return self._send(400, b'{"error": "json"}')
            if reason not in ("fantome", "annulation"):
                return self._send(400, b'{"error": "raison"}')
            result = registry.cancel(parts[1], reason, str(game)[:80] if game else None)
            if result is None:
                return self._send(404, b'{"error": "fl\xc3\xa9chette inconnue"}')
            return self._send(200, json.dumps(result, ensure_ascii=False).encode())
        # POST /learning/reset : oublie les ajustements appris (les exemples restent).
        if parts == ["learning", "reset"]:
            registry.learner.reset()
            registry.detector.model = None
            return self._send(200, json.dumps(registry.learner.stats(), ensure_ascii=False).encode())
        cam = registry.get(parts[1]) if len(parts) == 3 and parts[0] == "cam" else None
        # POST /cam/<id>/calib {"points": [[x, y] x 5]} (pleine résolution), [] : oublie la calibration.
        if cam is not None and parts[2] == "calib":
            return self._calib(cam)
        # POST /cam/<id>/name {"name": "Haut"} : la caméra garde ce nom même changée de port.
        if cam is None or parts[2] != "name":
            return self._send(404, b'{"error": "introuvable"}')
        try:
            name = str(self._body().get("name") or "").strip()[:24]
        except ValueError:
            return self._send(400, b'{"error": "nom"}')
        if not registry.rename(cam, name):
            return self._send(503, b'{"error": "camera"}')
        self._send(200, json.dumps(cam.status(), ensure_ascii=False).encode())

    def _calib(self, cam):
        if not cam.label:
            return self._send(409, json.dumps({"error": "nomme d'abord la caméra"}, ensure_ascii=False).encode())
        try:
            points = self._body().get("points") or []
            size = cam.size or (1280, 720)
            cal = detector.Calibration(points, size) if points else None
        except (ValueError, TypeError, cv2.error):
            return self._send(400, json.dumps({"error": "points incohérents (5 ou 8 points, sur les bonnes bandes)"},
                                              ensure_ascii=False).encode())
        registry.calibs.set(cam.label, cal)
        registry.detector.forget(cam.label)
        registry.publish_status("online")
        body = cam.status()
        body["error_px"] = round(cal.error(), 1) if cal else None
        self._send(200, json.dumps(body, ensure_ascii=False).encode())

    def _full(self, cam, overlay):
        """Image pleine résolution, avec la cible calibrée dessinée par-dessus si overlay."""
        if not cam.plugged:
            return self._send(503, b'{"error": "camera"}')
        cam.touch()
        deadline = time.monotonic() + 8
        while not cam.ready and time.monotonic() < deadline:
            time.sleep(0.1)
        frame = cam.frame
        if frame is None:
            return self._send(503, b'{"error": "camera"}')
        img = frame.copy()
        cal = registry.calibs.get(cam.label)
        if overlay and cal is not None:
            detector.draw_board(img, cal)
        ok, buf = cv2.imencode(".jpg", img, [cv2.IMWRITE_JPEG_QUALITY, 88])
        if not ok:
            return self._send(503, b'{"error": "camera"}')
        self._send(200, buf.tobytes(), "image/jpeg")

    def _snapshot(self, cam):
        if not cam.plugged:
            return self._send(503, b'{"error": "camera"}')
        cam.touch()
        _, jpeg = cam.wait_frame(cam.seq, timeout=8)
        if jpeg is None:
            return self._send(503, b'{"error": "camera"}')
        self._send(200, jpeg, "image/jpeg")

    def _stream(self, cam):
        if not cam.plugged:
            return self._send(503, b'{"error": "camera"}')
        self.send_response(200)
        self.send_header("Content-Type", "multipart/x-mixed-replace; boundary=frame")
        self.send_header("Cache-Control", "no-store")
        self.send_header("Access-Control-Allow-Origin", "*")
        self.send_header("Connection", "close")
        self.end_headers()
        self.close_connection = True
        seq = -1
        try:
            while cam.plugged:
                cam.touch()
                new, jpeg = cam.wait_frame(seq)
                if new == seq or jpeg is None:
                    if not cam.streaming and cam.error:
                        break
                    continue
                seq = new
                self.wfile.write(b"--frame\r\nContent-Type: image/jpeg\r\nContent-Length: %d\r\n\r\n" % len(jpeg))
                self.wfile.write(jpeg + b"\r\n")
        except (BrokenPipeError, ConnectionResetError, TimeoutError):
            pass


def detect_status():
    return {
        "mode": registry.mode,
        "detecting": registry.detecting,
        "playing": registry.playing,
        "test": max(0, int(registry.test_until - time.monotonic())),
        "darts": registry.detector.darts,
        "events": registry.events,
        "points": detector.CALIB_HELP,
        "spec": detector.CALIB_SPEC,
        "legacy": detector.LEGACY_SPEC,
        "rings": registry.calibs.rings(),
        "rings_standard": detector.STANDARD_RINGS,
        "cams": [c.status() for c in registry.ordered()],
    }


def read_body(handler):
    """Corps d'une requête, avec Content-Length ou en "chunked" (le HttpClient de Dart, par défaut)."""
    if "chunked" in handler.headers.get("Transfer-Encoding", "").lower():
        data = b""
        while True:
            size = int(handler.rfile.readline().split(b";")[0].strip() or b"0", 16)
            if size == 0:
                handler.rfile.readline()
                return data
            data += handler.rfile.read(size)
            handler.rfile.readline()
    return handler.rfile.read(int(handler.headers.get("Content-Length", 0) or 0))


def local_ip():
    try:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
            s.connect((MQTT_HOST, MQTT_PORT))
            return s.getsockname()[0]
    except OSError:
        return socket.gethostname()


def base_url():
    return f"http://{local_ip()}:{PORT}"


def _read(path):
    try:
        with open(path) as f:
            return f.read().strip() or None
    except OSError:
        return None


def system_bootstrap(registry):
    """Premier passage du système (OS, paquets, services) sur un Pi dont thibsdarts-update est trop
    ancien pour connaître system/apply. Un thibsdarts-update récent s'en charge tout seul."""
    time.sleep(60)  # laisse l'ancien thibsdarts-update finir son contrôle de santé
    pkg = "/opt/thibsdarts/system"
    while True:
        want = _read(f"{pkg}/ID")
        updater = _read("/usr/local/sbin/thibsdarts-update") or ""
        if (DRY_POWER or want is None or want == _read("/etc/thibsdarts/system-id")
                or "system/apply" in updater or os.path.exists("/data/system/pending")):
            return
        if not registry.playing:
            print("système pas encore installé : system/apply", flush=True)
            subprocess.Popen(["sudo", "-n", "systemd-run", "--collect", "--unit=thibsdarts-system-now",
                              f"{pkg}/apply", "--reboot"])
            return
        time.sleep(600)


def main():
    registry.refs = identity.RefStore(DATA_DIR)
    registry.calibs = detector.CalibStore(DATA_DIR)
    registry.traces = traces.TraceStore(DATA_DIR, registry.segment)
    registry.learner = learning.Learner(DATA_DIR, detector.fuse, registry.segment)
    registry.debug = debugmode.DebugMode(DATA_DIR)
    registry.detector.model = None if registry.learner.model.empty else registry.learner.model
    client = new_client("dartos-cam-vision")
    client.will_set(STATUS_TOPIC, registry.status("offline"), qos=1, retain=True)
    def on_connect(c, *_):
        c.subscribe(CMD_TOPIC, qos=1)
        c.subscribe(STATE_TOPIC, qos=1)
        c.subscribe(TURN_TOPIC, qos=1)
        c.subscribe(LIGHT_TOPIC, qos=0)
        c.subscribe(debugmode.SET_TOPIC, qos=1)
        c.subscribe(debugmode.MARK_TOPIC, qos=1)
        c.subscribe(debugmode.TRUTH_TOPIC, qos=1)
        registry.publish_status("online")
        registry.debug.publish_state()

    def on_state(c, userdata, msg):
        try:
            on = bool(json.loads(msg.payload).get("playing"))
        except (ValueError, AttributeError):
            on = False
        if on != registry.playing:
            print(f"hub : partie {'en cours' if on else 'arrêtée'}", flush=True)
            registry.playing = on
            registry.publish_status("online")

    def on_light(c, userdata, msg):
        try:
            d = json.loads(msg.payload)
            until = int(d.get("until", 0))
        except (ValueError, AttributeError, TypeError):
            return
        if d.get("rebase"):
            registry.rebase = True
        # Jamais plus de 10 s de pause d'un coup, même si le message est faux.
        registry.light_until = min(until, int(time.time() * 1000) + 10000)

    def on_debug_set(c, userdata, msg):
        try:
            d = json.loads(msg.payload)
        except ValueError:
            return
        if isinstance(d, dict) and not msg.retain:
            registry.debug.set(d)

    def on_debug_mark(c, userdata, msg):
        if msg.retain:
            return
        try:
            registry.mark(json.loads(msg.payload))
        except ValueError:
            registry.mark()

    def on_debug_truth(c, userdata, msg):
        try:
            d = json.loads(msg.payload)
        except ValueError:
            return
        if isinstance(d, dict) and not msg.retain and registry.debug.on:
            registry.truth(d)

    def on_turn(c, userdata, msg):
        registry.detector.end_turn()

    def on_power(c, userdata, msg):
        # Le hub s'éteint ou redémarre : le Pi 5 fait pareil.
        try:
            action = json.loads(msg.payload).get("action")
        except (ValueError, AttributeError):
            return
        if msg.retain:
            return
        # Mise à jour et reset usine : dans leur propre unité systemd, pour survivre à l'arrêt de ce service.
        if action in ("update", "factory-reset"):
            cmd = (["/usr/local/sbin/thibsdarts-update", "--force"] if action == "update"
                   else ["/usr/local/sbin/thibsdarts-factory-reset"])
            print(f"demande du hub : {action}{' (essai)' if DRY_POWER else ''}", flush=True)
            if action == "factory-reset":
                registry.publish_status("offline")
            if not DRY_POWER:
                subprocess.Popen(["sudo", "-n", "systemd-run", "--collect", f"--unit=thibsdarts-{action}-now", *cmd])
            return
        if action not in ("poweroff", "reboot"):
            return
        print(f"demande du hub : {action}{' (essai, rien ne s’éteint)' if DRY_POWER else ''}", flush=True)
        registry.publish_status("offline")
        if not DRY_POWER:
            subprocess.Popen(["sudo", "-n", "systemctl", action])

    client.on_connect = on_connect
    client.message_callback_add(CMD_TOPIC, on_power)
    client.message_callback_add(STATE_TOPIC, on_state)
    client.message_callback_add(TURN_TOPIC, on_turn)
    client.message_callback_add(LIGHT_TOPIC, on_light)
    client.message_callback_add(debugmode.SET_TOPIC, on_debug_set)
    client.message_callback_add(debugmode.MARK_TOPIC, on_debug_mark)
    client.message_callback_add(debugmode.TRUTH_TOPIC, on_debug_truth)
    registry.debug.client = client
    client.reconnect_delay_set(1, 30)
    client.connect_async(MQTT_HOST, MQTT_PORT, keepalive=30)
    client.loop_start()
    registry.client = client

    def watch():
        n = 0
        while True:
            registry.scan()
            registry.retry_unknown()
            n += 1
            if n % 10 == 0:
                registry.publish_status("online")  # température à jour toutes les 30 s
            time.sleep(3)

    threading.Thread(target=watch, daemon=True).start()
    threading.Thread(target=system_bootstrap, args=(registry,), daemon=True).start()
    threading.Thread(target=registry.detect_loop, daemon=True).start()
    try:
        # Vidéoprojecteur (page HDMI + /calib sur le port 8082) dans le même service : livré par OTA.
        sys.path.insert(0, os.path.join(os.path.dirname(__file__), "..", "projector"))
        import projector_server
        projector_server.start()
    except Exception as e:  # le projecteur ne doit jamais empêcher la détection de tourner
        print(f"projecteur non démarré : {e}", flush=True)
    server = ThreadingHTTPServer(("0.0.0.0", PORT), Handler)
    server.daemon_threads = True
    print(f"aperçu caméras sur {base_url()}", flush=True)
    try:
        server.serve_forever()
    finally:
        registry.publish_status("offline")
        client.loop_stop()


if __name__ == "__main__":
    main()
