"""Références du détecteur Python pour tests/against_python.rs. Usage : reference.py dossier [static|sequences]
Fabrique des scènes synthétiques (celles de cam/vision/tests/test_detector.py), y fait tourner
cam/vision/detector.py et écrit images, calibrations et résultats attendus dans le dossier."""
import json
import os
import sys

import cv2
import numpy as np

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "..", "..", "..", "vision", "tests"))
try:
    import paho.mqtt.client  # noqa: F401
except ImportError:
    # Le lien MQTT ne sert pas ici : un faux module suffit pour importer les scènes de test.
    import types
    pkg, mqtt, client = types.ModuleType("paho"), types.ModuleType("paho.mqtt"), types.ModuleType("paho.mqtt.client")
    pkg.mqtt, mqtt.client = mqtt, client
    sys.modules.update({"paho": pkg, "paho.mqtt": mqtt, "paho.mqtt.client": client})
import test_detector as T  # noqa: E402

detector = T.detector
out_dir = sys.argv[1]
lines = []


def emit(key, *vals):
    lines.append(" ".join([key] + [repr(float(v)) if isinstance(v, (float, np.floating)) else str(v) for v in vals]))


def save(name, img):
    cv2.imwrite(os.path.join(out_dir, name + ".pgm"), img)


def emit_cal(cal):
    emit("H", *[float(v) for v in cal.H.ravel()])
    if cal.rvec is None:
        emit("P")
    else:
        R, _ = cv2.Rodrigues(cal.rvec)
        P = cal.K @ np.column_stack([R, cal.tvec.reshape(3)])
        emit("P", *[float(v) for v in P.ravel()])
    emit("side", 1.0 if cal.cam_pos is not None and cal.cam_pos[2] > 0 else -1.0)


def emit_result(key, o, why):
    if o is None:
        emit(key, "err", (why[0] if why else "aucune tache").replace(" ", "_"))
        return
    d = o["dir"] if o["dir"] is not None else (float("nan"), float("nan"))
    emit(key, "ok", *[float(v) for v in (*o["tip"], *d, *o["tip_img"], *o["tail_img"])], int(o["area"]),
         float(o["length"]), *[int(v) for v in o["bbox"]], mask_sum(o["mask"]))


def mask_sum(mask):
    """Empreinte du masque : change si un seul pixel change de place."""
    idx = np.flatnonzero(mask.ravel() > 0).astype(np.int64)
    return int(((idx % 65521 + 1) * (idx % 251 + 1)).sum())


def one_cam(name, bg, cur, cal):
    save(name + "_bg", bg)
    save(name + "_cur", cur)
    emit("cam", name)
    emit_cal(cal)
    why = []
    emit_result("plain", detector.find_dart(bg, cur, cal, why), why)


tex = T.board_texture()
K = T.K
mode = sys.argv[2] if len(sys.argv) > 2 else "static"


def finish():
    with open(os.path.join(out_dir, "cases.txt"), "w") as f:
        f.write("\n".join(lines) + "\n")
    sys.exit(0)


def sequences():
    """Suites d'images passées à Detector.step(), avec une horloge simulée."""
    import math
    import time
    clock = [0.0]
    time.monotonic = lambda: clock[0]
    names = list(detector.PRESET_DIRS)
    cams = {n: T.pose(d) for n, d in detector.PRESET_DIRS.items()}
    dt = 1 / 30
    count = [0]

    def run(seed, calm_s, early, script):
        np.random.seed(seed)
        clock[0] = 0.0
        detector.CALM_S, detector.EARLY = calm_s, early
        cals = {n: T.calib_for(R, t) for n, (R, t) in cams.items()}
        events = []
        det = detector.Detector(lambda x, y, info: events.append(("dart", x, y, info)),
                                lambda: events.append(("takeout",)), log=lambda m: None)
        emit("seq", calm_s, int(early))
        for n in names:
            emit_cal(cals[n])
        state = {"thrown": [], "light": 0, "absent": set(), "blank": False, "nocal": set()}

        def step():
            frames = {}
            for i, n in enumerate(names):
                if n in state["absent"]:
                    continue
                if state["blank"]:
                    g = np.full((T.H, T.W), 128, np.uint8)
                else:
                    g = T.render(*cams[n], tex, state["thrown"])
                    g = np.clip(g.astype(np.int16) + state["light"], 0, 255).astype(np.uint8)
                frames[n] = g
                save(f"q{count[0]}_{i}", g)
            events.clear()
            det.step(frames, {n: c for n, c in cals.items() if n not in state["nocal"]}, clock[0])
            emit("step", count[0], clock[0], "".join("1" if n in frames else "0" for n in names),
                 "".join("0" if n in state["nocal"] else "1" for n in names))
            if not events:
                emit("ev", "none")
            for e in events:
                if e[0] == "takeout":
                    emit("ev", "takeout")
                else:
                    info = e[3]
                    emit("ev", "dart", float(e[1]), float(e[2]),
                         -1 if info["delay_ms"] is None else int(info["delay_ms"]), len(info["obs"]))
            emit("state", det.darts, int(det.turn_over))
            count[0] += 1
            clock[0] += dt

        script(state, step, det)
        emit("end")

    def steps(step, k):
        for _ in range(k):
            step()

    def basic(state, step, det):
        steps(step, 5)
        for tgt in [(0, -103), (40, 60), (-120, 20)]:
            state["thrown"].append(tgt)
            steps(step, 9)
        state["blank"] = True  # main devant
        step()
        state["blank"] = False
        state["thrown"].clear()
        steps(step, 9)

    def light_and_turns(state, step, det):
        steps(step, 5)
        state["thrown"].append((30, -80))
        steps(step, 9)
        state["thrown"].clear()  # lampe allumée pendant qu'on retire
        state["light"] = 25
        steps(step, 9)
        state["thrown"].append((-50, 40))
        steps(step, 9)
        det.end_turn()
        emit("end_turn")
        state["thrown"].append((60, 60))  # fléchette du joueur suivant
        steps(step, 9)
        det.end_turn()
        emit("end_turn")
        state["thrown"].clear()  # retrait après fin de tour
        steps(step, 9)

    def vibrating(state, step, det):
        steps(step, 6)
        tgt = (40, 60)
        state["thrown"].append(tgt)
        for i in range(30):
            amp = 12 * math.exp(-i / 8) if i < 21 else 0
            state["thrown"][-1] = (tgt[0], tgt[1], amp * (1 if i % 2 else -1), 0.0) if amp else tgt
            step()

    def second_before_calm(state, step, det):
        steps(step, 6)
        a, b = (40, 60), (40, 100)
        state["thrown"].append(a)
        for i in range(8):
            amp = 12 * math.exp(-i / 8)
            state["thrown"][-1] = (a[0], a[1], amp * (1 if i % 2 else -1), 0.0)
            step()
        state["thrown"][-1] = a
        state["thrown"].append(b)
        clock[0] += 2.0
        steps(step, 10)

    def slow_and_missing(state, step, det):
        steps(step, 8)
        state["thrown"].append((40, 60))
        steps(step, 9)
        state["thrown"].append((-120, 20))  # puis lent changement de lumière : pas de décision
        step()
        for _ in range(8):
            state["light"] += 4
            step()
        steps(step, 8)
        state["absent"].add("Bas")  # une caméra disparaît, une fléchette arrive, la caméra revient
        steps(step, 3)
        state["thrown"].append((60, -60))
        steps(step, 8)
        state["absent"].clear()
        steps(step, 4)
        state["nocal"].add("Haut gauche")  # une caméra sans calibration
        state["thrown"].append((-30, -30))
        steps(step, 8)
        clock[0] += 6.0  # longue pause : le fond suit la lumière
        state["light"] += 3
        steps(step, 4)

    run(1, 0.15, True, basic)
    run(5, 0.0, True, light_and_turns)
    run(3, 0.15, True, vibrating)
    run(4, 0.15, True, second_before_calm)
    run(6, 0.15, False, slow_and_missing)
    finish()


def app_scene():
    """Une cible vue par les 3 caméras, vide puis avec une fléchette, en JPEG comme une vraie
    caméra, et les 17 points à cliquer de chaque caméra : pour l'essai du service entier."""
    np.random.seed(7)
    board = [detector.spec_point(k, a, detector.STANDARD_RINGS) for k, a in detector.CALIB_SPEC]
    for i, d in enumerate(detector.PRESET_DIRS.values()):
        R, t = T.pose(d)
        pts, _ = cv2.projectPoints(np.float64([(x, y, 0) for x, y in board]), cv2.Rodrigues(R)[0], t, K, None)
        emit("points", *[float(v) for v in pts.ravel()])
        for name, darts in (("vide", []), ("fleche", [(40, 60)])):
            cv2.imwrite(os.path.join(out_dir, f"app_{name}_{i}.jpg"), T.render(R, t, tex, darts), [cv2.IMWRITE_JPEG_QUALITY, 95])
    finish()


if mode == "app":
    app_scene()
if mode == "sequences":
    sequences()

# 1. Une caméra : fût en pointillés + empennage rond + parasite ; bruit aligné ; empennage décalé.
np.random.seed(3)
n = 0
for cname, d in detector.PRESET_DIRS.items():
    R, t = T.pose(d)
    cal = T.calib_for(R, t)
    rvec, _ = cv2.Rodrigues(R)
    for tgt in [(10, -60), (45, -25), (-80, 70), (0, 0), (150, 90)]:
        bg = T.render(R, t, tex)
        p, _ = cv2.projectPoints(np.float64([(*tgt, 0), (*tgt, -45), (*tgt, -70), (*tgt, -110)]), rvec, t, K, None)
        p = p.reshape(-1, 2)
        # a) fût en pointillés, empennage rond, parasite
        cur = bg.copy()
        for k in range(0, 10, 2):
            a, b = p[0] + (p[2] - p[0]) * k / 10, p[0] + (p[2] - p[0]) * (k + 1) / 10
            cv2.line(cur, tuple(np.int32(a)), tuple(np.int32(b)), T.shade(bg, a), 3)
        cv2.circle(cur, tuple(np.int32((p[2] + p[3]) / 2)), 28, 255, -1)
        cv2.rectangle(cur, (20, 20), (130, 140), 255, -1)
        emit("case", "single")
        one_cam(f"s{n}", bg, cur, cal)
        n += 1
        # b) bruit aligné au-delà de la pointe
        cur = bg.copy()
        cv2.line(cur, tuple(np.int32(p[0])), tuple(np.int32(p[2])), T.shade(bg, p[0]), 4)
        cv2.line(cur, tuple(np.int32(p[2])), tuple(np.int32(p[3])), 255, 9)
        u = (p[0] - p[3]) / np.linalg.norm(p[0] - p[3])
        for k in range(1, 6):
            q = p[0] + u * 90 * k
            cv2.circle(cur, tuple(np.int32(q)), 4, T.shade(bg, q), -1)
        emit("case", "single")
        one_cam(f"s{n}", bg, cur, cal)
        n += 1
        # c) empennage décalé sur le côté
        cur = bg.copy()
        cv2.line(cur, tuple(np.int32(p[0])), tuple(np.int32(p[1])), T.shade(bg, p[0]), 5)
        cv2.line(cur, tuple(np.int32(p[1])), tuple(np.int32(p[2])), 255, 4)
        c = (p[2] + p[3]) / 2 + np.float64([22, 0])
        cv2.ellipse(cur, tuple(np.int32(c)), (30, 22), 0, 0, 360, 255, -1)
        emit("case", "single")
        one_cam(f"s{n}", bg, cur, cal)
        n += 1
    # d) rien du tout, et une main (trop gros)
    bg = T.render(R, t, tex)
    emit("case", "single")
    one_cam(f"s{n}", bg, T.render(R, t, tex), cal)
    n += 1
    cur = bg.copy()
    cv2.rectangle(cur, (300, 100), (900, 600), 255, -1)
    emit("case", "single")
    one_cam(f"s{n}", bg, cur, cal)
    n += 1

# 2. Trois caméras, fléchette et son ombre à plat sur la cible (vidéoprojecteur).
np.random.seed(7)
cams = {name: T.pose(d) for name, d in detector.PRESET_DIRS.items()}
cals = {name: T.calib_for(R, t) for name, (R, t) in cams.items()}
names = list(cams)
for m, (tgt, sh) in enumerate([((0, -103), (60, 25)), ((40, 60), (-50, 40)), ((-120, 20), (30, -70)),
                              ((5, 5), (0, 0)), ((90, -90), (45, 45))]):
    shadow = tex.copy()
    if sh != (0, 0):
        c = tex.shape[0] / 2
        a, b = (np.float64(tgt) * T.S + c), ((np.float64(tgt) + sh) * T.S + c)
        cv2.line(shadow, tuple(np.int32(a)), tuple(np.int32(b)), (0, 0, 0), int(7 * T.S))
        cv2.circle(shadow, tuple(np.int32(b)), int(14 * T.S), (0, 0, 0), -1)
    bgs = {k: T.render(R, t, tex) for k, (R, t) in cams.items()}
    curs = {k: T.render(R, t, shadow, [tgt]) for k, (R, t) in cams.items()}
    masks = {k: detector.diff_mask(bgs[k], curs[k]) for k in names}
    flat = detector.on_plane(masks, cals)
    emit("case", "multi", len(names))
    obs_plain, obs_rm = [], []
    for k in names:
        tag = f"m{m}_{names.index(k)}"
        one_cam(tag, bgs[k], curs[k], cals[k])
        if lines[-1].split()[1] == "ok":
            obs_plain.append(dict(detector.find_dart(bgs[k], curs[k], cals[k]), cam=k))
        save(tag + "_mask", masks[k])
        save(tag + "_flat", flat[k])
        why = []
        o = detector.find_dart(bgs[k], curs[k], cals[k], why, remove=flat[k])
        emit_result("removed", o, why)
        if o is not None:
            obs_rm.append(dict(o, cam=k))
    for key, obs in (("fuse_plain", obs_plain), ("fuse_removed", obs_rm)):
        if obs:
            x = detector.fuse(obs)
            emit(key, int(detector._pair_agrees(obs)), float(x[0]), float(x[1]))
        else:
            emit(key, "none")
    if m == 0:
        # Trace de cette fléchette, écrite par la version Python : deux caméras l'ont vue, pas la troisième.
        import traces  # noqa: E402
        sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(traces.__file__)), "..", "simulator"))
        import dartlink  # noqa: E402
        store = traces.TraceStore(os.path.join(out_dir, "data-py"), lambda x, y: dartlink.segment_name(*dartlink.dart_at(x, y)))
        assert len(obs_plain) == 3
        seen = obs_plain[:-1]
        x = detector.fuse(seen)
        tid = "0f8fad5b-d9cb-469f-a165-70867728950e"
        store._write(tid, {"obs": seen, "frames": {k: (bgs[k], curs[k]) for k in names},
                           "change": {k: 0.0123 * (i + 1) for i, k in enumerate(names)}, "why": {names[-1]: "tache trop petite"},
                           "x": float(x[0]), "y": float(x[1]), "raw": (float(x[0]) + 1.26, float(x[1]) - 0.74)})
        store.keep_ghost(tid, {"game": "501"})
        emit("trace", tid, float(x[0]), float(x[1]))

# 3. Croisement des caméras sur des observations au hasard (accords, désaccords, caméra aberrante).
rng = np.random.RandomState(11)
for _ in range(300):
    k = rng.randint(1, 4)
    truth = rng.uniform(-150, 150, 2)
    emit("case", "fuse", k)
    obs = []
    for i in range(k):
        mode = rng.randint(0, 5)
        tip = truth + rng.normal(0, 3, 2) if mode else rng.uniform(-250, 250, 2)
        ang = rng.uniform(0, 2 * np.pi)
        d = np.float64([np.cos(ang), np.sin(ang)])
        if mode in (1, 2):  # pointe mal vue en profondeur, droite juste
            tip = truth + d * rng.uniform(-60, 60) + rng.normal(0, 2, 2)
        o = {"cam": i, "tip": tip, "dir": None if rng.randint(0, 8) == 0 else d,
             "length": float(rng.uniform(20, 300)), "weight": float(rng.choice([1.0, 1.0, 0.5, 2.0]))}
        obs.append(o)
        dd = o["dir"] if o["dir"] is not None else (float("nan"), float("nan"))
        emit("obs", float(tip[0]), float(tip[1]), float(dd[0]), float(dd[1]), o["weight"], o["length"])
    x = detector.fuse(obs)
    emit("fused", int(detector._pair_agrees(obs)), float(x[0]), float(x[1]))

# 4. Droite robuste seule.
for i in range(40):
    cnt = int(rng.choice([1, 2, 3, 7, 12, 60, 400, 3000]))
    ang = rng.uniform(0, np.pi)
    ts = rng.uniform(-80, 80, cnt)
    pts = np.column_stack([300 + ts * np.cos(ang), 200 + ts * np.sin(ang)]) + rng.normal(0, 1.5, (cnt, 2))
    far = rng.rand(cnt) < 0.15
    pts[far] += rng.uniform(-40, 40, (int(far.sum()), 2))
    pts = np.float32(np.round(pts)) if i % 2 else np.float32(pts)
    line = cv2.fitLine(pts, cv2.DIST_HUBER, 0, 0.01, 0.01).ravel()
    emit("case", "line", cnt)
    emit("pts", *[float(v) for v in pts.ravel()])
    emit("line", *[float(v) for v in line])

# 5. Lumière.
for i in range(6):
    a = detector.small_gray(T.render(*cams[names[i % 3]], tex))
    gain, shift = [(1.0, 0.0), (1.2, 10.0), (0.8, -20.0), (1.5, 30.0), (0.5, 40.0), (2.0, -60.0)][i]
    b = np.clip(a.astype(np.float32) * gain + shift + rng.normal(0, 2, a.shape), 0, 255).astype(np.uint8)
    if i % 2:
        cv2.line(b, (100, 60), (140, 120), 255, 3)
    save(f"l{i}_a", a)
    save(f"l{i}_b", b)
    save(f"l{i}_match", detector.match_light(a, b))
    emit("case", "light", i)
    emit("changed_light", float(detector.changed_light(a, b)), float(detector.changed_light(a, b, 15)))

# 6. Calibration à partir des points cliqués (17 ou 5 points, caméras et clics variés).
for i in range(60):
    ang = rng.uniform(0, 2 * np.pi)
    R, t = T.pose((np.cos(ang), np.sin(ang)), dist=rng.uniform(220, 420), height=-rng.uniform(50, 160))
    rvec, _ = cv2.Rodrigues(R)
    rings = {"double_in": 162.0 + rng.uniform(-3, 3), "triple_out": 107.0 + rng.uniform(-3, 3),
             "triple_in": 99.0 + rng.uniform(-3, 3)}
    if i % 15 == 14:
        rings["triple_in"] = 60.0  # bande mal placée : calibration refusée
    spec = detector.CALIB_SPEC if i % 3 else detector.LEGACY_SPEC
    board = [detector.spec_point(k, a, rings) for k, a in spec]
    pts, _ = cv2.projectPoints(np.float64([(x, y, 0) for x, y in board]), rvec, t, K, None)
    pts = pts.reshape(-1, 2) + rng.normal(0, rng.choice([0.0, 0.5, 2.0]), (len(board), 2))
    emit("case", "calib", len(pts))
    emit("points", *[float(v) for v in pts.ravel()])
    try:
        cal = detector.Calibration(pts, (T.W, T.H))
    except ValueError as e:
        emit("refused", str(e).replace(" ", "_"))
        continue
    emit("accepted")
    emit_cal(cal)
    emit("rings", cal.rings["double_in"], cal.rings["triple_out"], cal.rings["triple_in"])
    emit("error", cal.error())
    probes = [(640.0, 360.0), (200.0, 150.0), (1000.0, 500.0), (640.0, 700.0), (50.0, 360.0)]
    emit("normal", *[float(v) for q in probes for v in cal.normal_dir(q)])
# 7. Le fichier calibration.json écrit par la version Python (CalibStore), relu par le Rust.
os.makedirs(os.path.join(out_dir, "store"), exist_ok=True)
store = detector.CalibStore(os.path.join(out_dir, "store"))
np.random.seed(21)
emit("case", "store", len(names) + 1)
for k in names:
    R, t = cams[k]
    rvec, _ = cv2.Rodrigues(R)
    rings = {"double_in": 160.5, "triple_out": 108.2, "triple_in": 97.9}
    spec = detector.CALIB_SPEC if k != "Bas" else detector.LEGACY_SPEC  # une ancienne calibration à 5 points
    board = [detector.spec_point(key, a, rings) for key, a in spec]
    pts, _ = cv2.projectPoints(np.float64([(x, y, 0) for x, y in board]), rvec, t, K, None)
    store.set(k, detector.Calibration(pts.reshape(-1, 2) + np.random.normal(0, 0.7, (len(board), 2)), (T.W, T.H)))
# Relu comme au démarrage du service, avec en plus une entrée abîmée (ignorée) dans le fichier.
raw = json.load(open(store.file))
raw["Cassée"] = {"points": [[1, 2], [3, 4]], "size": [1280, 720]}
json.dump(raw, open(store.file, "w"), ensure_ascii=False, indent=2)
store = detector.CalibStore(os.path.join(out_dir, "store"))
for k in names:
    emit("name", k.replace(" ", "_"))
    emit_cal(store.get(k))
    emit("rings", *[store.get(k).rings[r] for r in ("double_in", "triple_out", "triple_in")])
emit("mean_rings", *[store.rings()[r] for r in ("double_in", "triple_out", "triple_in")])
# 8. Segments de la cible et apprentissage des corrections (mêmes fichiers que le service).
import learning  # noqa: E402
from dartlink import dart_at, segment_name  # noqa: E402

emit("case", "segments", 400)
for _ in range(400):
    x, y = rng.uniform(-190, 190, 2) if rng.rand() < 0.8 else rng.normal(0, 8, 2)
    rg = {"double_in": 160.5, "triple_out": 108.2, "triple_in": 97.9}
    emit("seg", float(x), float(y), segment_name(*dart_at(x, y)), segment_name(*dart_at(x, y, rg)))

ldir = os.path.join(out_dir, "learn")
os.makedirs(ldir, exist_ok=True)
seg_of = lambda x, y: segment_name(*dart_at(x, y))  # noqa: E731
learner = learning.Learner(ldir, detector.fuse, seg_of)
bias = {"Bas": np.float64([5.0, 1.0]), "Haut gauche": np.float64([0.0, 0.0]), "Haut droite": np.float64([-1.0, 9.0])}
noise = {"Bas": 1.0, "Haut gauche": 1.0, "Haut droite": 6.0}
emit("case", "learning")
ids = []
for i in range(260):
    truth = rng.uniform(-120, 120, 2)
    obs = []
    for k in names:
        if rng.rand() < 0.1:
            continue
        ang = rng.uniform(0, 2 * np.pi)
        d = np.float64([np.cos(ang), np.sin(ang)])
        tip = truth + bias[k] + rng.normal(0, noise[k], 2) + d * rng.uniform(-20, 20)
        obs.append({"cam": k, "tip": tip, "dir": None if rng.rand() < 0.05 else d, "length": 100.0})
    if not obs:
        continue
    x, y = detector.fuse(obs, learner.model)
    did = f"d{i}"
    ids.append(did)
    emit("add", did, float(x), float(y), len(obs))
    for o in obs:
        dd = o["dir"] if o["dir"] is not None else (float("nan"), float("nan"))
        emit("obs", o["cam"].replace(" ", "_"), float(o["tip"][0]), float(o["tip"][1]), float(dd[0]), float(dd[1]))
    learner.add(did, obs, float(x), float(y))
    r = rng.rand()
    if r < 0.55:
        h = learner.correct(did, seg_of(*truth), float(truth[0]), float(truth[1]))
        emit("correct", did, seg_of(*truth), float(truth[0]), float(truth[1]))
        emit("hist", int(h["kept"]), h["old_good"], h["new_good"], h["old_err"], h["new_err"], h["examples"])
    elif r < 0.62:
        h = learner.correct(did, "T20")
        emit("correct", did, "T20", float("nan"), float("nan"))
        emit("hist", int(h["kept"]), h["old_good"], h["new_good"], h["old_err"], h["new_err"], h["examples"])
    elif r < 0.68:
        victim = ids[int(rng.randint(0, len(ids)))]
        learner.cancel(victim, "fantome" if rng.rand() < 0.5 else "annulation")
        emit("cancel", victim, learner.examples[[e["id"] for e in learner.examples].index(victim)]["cancelled"])
emit("done", int(learner.model.empty))
json.dump(learner.stats(), open(os.path.join(out_dir, "stats.json"), "w"), ensure_ascii=False)
# 9. PNG : des fichiers écrits par OpenCV (masque, image de référence, couleur) à relire par le Rust.
pdir = os.path.join(out_dir, "png")
os.makedirs(pdir, exist_ok=True)
emit("case", "png")
ref_img = cv2.resize(bgs[names[0]], (640, 360), interpolation=cv2.INTER_AREA)
noise_img = rng.randint(0, 256, (37, 53)).astype(np.uint8)
mask_img = np.zeros((90, 210), np.uint8)
cv2.line(mask_img, (5, 80), (200, 10), 255, 7)
smooth = cv2.GaussianBlur(rng.randint(0, 256, (120, 160)).astype(np.uint8), (0, 0), 6)
for name, img in (("ref", ref_img), ("bruit", noise_img), ("masque", mask_img), ("lisse", smooth), ("un", np.uint8([[7]]))):
    cv2.imwrite(os.path.join(pdir, name + ".png"), img)
    save("png/" + name, img)
    emit("png", name)
color = cv2.cvtColor(smooth, cv2.COLOR_GRAY2BGR)
color[:, :, 2] = 255 - color[:, :, 2]
color[:, :, 0] //= 2
cv2.imwrite(os.path.join(pdir, "couleur.png"), color)
save("png/couleur", cv2.imread(os.path.join(pdir, "couleur.png"), cv2.IMREAD_GRAYSCALE))
emit("png", "couleur")
finish()
