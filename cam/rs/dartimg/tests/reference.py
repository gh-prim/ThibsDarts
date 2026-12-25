"""Références OpenCV pour tests/against_opencv.rs. Usage : reference.py dossier
Lit a.pgm, b.pgm et mask.pgm dans le dossier, écrit les résultats OpenCV à côté."""
import json
import sys

import cv2
import numpy as np

d = sys.argv[1]
a = cv2.imread(f"{d}/a.pgm", cv2.IMREAD_GRAYSCALE)
b = cv2.imread(f"{d}/b.pgm", cv2.IMREAD_GRAYSCALE)
mask = cv2.imread(f"{d}/mask.pgm", cv2.IMREAD_GRAYSCALE)
out = {}


def save(name, img):
    cv2.imwrite(f"{d}/{name}.pgm", img)


save("blur", cv2.GaussianBlur(a, (5, 5), 0))
thr = cv2.threshold(cv2.absdiff(a, b), 28, 255, cv2.THRESH_BINARY)[1]
save("thr", thr)
out["changed"] = cv2.countNonZero(thr) / a.size
for k in (3, 7, 9):
    ker = np.ones((k, k), np.uint8)
    save(f"erode{k}", cv2.erode(mask, ker))
    save(f"dilate{k}", cv2.dilate(mask, ker))
    save(f"open{k}", cv2.morphologyEx(mask, cv2.MORPH_OPEN, ker))
    save(f"close{k}", cv2.morphologyEx(mask, cv2.MORPH_CLOSE, ker))
# diff_mask() de detector.py
dd = cv2.absdiff(cv2.GaussianBlur(b, (5, 5), 0), cv2.GaussianBlur(a, (5, 5), 0))
m = cv2.threshold(dd, 28, 255, cv2.THRESH_BINARY)[1]
dm = cv2.morphologyEx(m, cv2.MORPH_OPEN, np.ones((3, 3), np.uint8))
save("diffmask", dm)
h, w = a.shape
if w % 4 == 0 and h % 4 == 0:
    save("shrink4", cv2.resize(a, (w // 4, h // 4), interpolation=cv2.INTER_AREA))
n, labels, stats, cent = cv2.connectedComponentsWithStats(mask, connectivity=8)
out["stats"] = [[int(v) for v in stats[i]] + [float(cent[i][0]), float(cent[i][1])] for i in range(1, n)]
# Image d'étiquettes renumérotée dans l'ordre de première apparition (l'ordre d'OpenCV n'est pas garanti).
order = {}
for v in labels.ravel():
    if v and v not in order:
        order[int(v)] = len(order) + 1
out["order"] = [k for k, _ in sorted(order.items(), key=lambda kv: kv[1])]
lut = np.zeros(n, np.uint16)
for k, v in order.items():
    lut[k] = v
cv2.imwrite(f"{d}/labels.pgm", lut[labels])
json.dump(out, open(f"{d}/out.json", "w"))
