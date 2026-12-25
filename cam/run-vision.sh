#!/bin/sh
# Lance le service caméras (et le serveur du vidéoprojecteur, dans le même programme).
# Par défaut : la version Python. La version Rust (cam/rs, compilée dans le paquet de mise à jour)
# ne tourne que si le fichier /data/thibsdarts/use-rust existe : on l'essaie et on revient en
# arrière en créant ou en supprimant ce fichier, puis `systemctl restart thibsdarts-vision`.
# Les deux lisent les mêmes fichiers de /data/thibsdarts : rien à recalibrer en passant de l'une à l'autre.
HERE="$(cd "$(dirname "$0")" && pwd)"
DATA="${DARTOS_DATA:-/data/thibsdarts}"
if [ -e "$DATA/use-rust" ] && [ -x "$HERE/bin/dartos-vision" ]; then
  echo "service caméras : version Rust"
  exec "$HERE/bin/dartos-vision"
fi
cd "$HERE/vision" && exec /usr/bin/python3 server.py
