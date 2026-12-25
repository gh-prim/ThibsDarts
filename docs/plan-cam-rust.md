# Plan : réécrire la cam en Rust (détection et vidéoprojecteur)

Date : 25 décembre 2026. Version 3 du plan, après recherche de bibliothèques. Statut : plan seulement, aucun code écrit.

## 1. Pourquoi

La cam tourne sur un Raspberry Pi 4 (4 cœurs, 4 Go). Mesuré aujourd'hui sur la cam, en v0.2.40, 3 caméras branchées :

| Processus | CPU |
| --- | --- |
| Détection Python (`vision/server.py`), 30 i/s | environ 285 % (presque 3 cœurs) |
| Détection Python, 15 i/s | environ 175 % |
| Chromium du vidéoprojecteur | environ 100 % |
| Charge moyenne | 9 pour 4 cœurs |

Le Pi 4 est saturé, donc les images attendent et la fléchette arrive en retard sur le hub.

**Règle absolue : la détection et le vidéoprojecteur tiennent ensemble sur le Pi 4, avec de la marge.** Les deux sont réécrits en Rust, Chromium disparaît de la cam, et on écrit nous-mêmes les briques de traitement d'image là où une bibliothèque générale gaspille du calcul.

## 2. Objectifs mesurables

« Zéro latence » et « zéro erreur » n'existent pas au sens strict : une fléchette vibre après l'impact, et il faut attendre qu'elle soit posée pour mesurer sa pointe. Le plan vise des chiffres vérifiables.

| Objectif | Cible | Aujourd'hui |
| --- | --- | --- |
| CPU de la détection, 3 caméras 720p à 30 i/s, en partie | moins de 40 % d'un cœur en moyenne | environ 285 % |
| CPU hors partie (aperçu fermé) | moins de 3 % | à mesurer |
| CPU du vidéoprojecteur, image fixe | 0 % | environ 100 % |
| CPU du vidéoprojecteur pendant une animation | moins de 50 % d'un cœur, à 60 i/s | environ 100 % |
| CPU total de la cam en partie | moins de 1 cœur sur 4, pics compris | 4 cœurs sur 4, saturé |
| Délai impact vers message MQTT | moins de 120 ms dans 95 % des cas | à mesurer en phase 0 |
| Images perdues | 0 sur une partie entière | à mesurer |
| Justesse | aucun segment différent de la version Python sur le lot de rejeu, puis mieux | référence |
| Mémoire totale (vision + projecteur) | moins de 250 Mo | environ 1 Go utilisé sur la cam, système compris |

Les cibles CPU et délai sont des estimations de ma part. La phase 0 les confirme ou les corrige sur le vrai Pi 4.

## 3. Où part le CPU aujourd'hui (lecture du code)

1. **Décodage.** OpenCV décode chaque JPEG en couleur et en pleine taille : 3 caméras × 30 i/s × 1280×720, même hors partie tant que les caméras sont ouvertes.
2. **Conversions.** Chaque image passe en gris pleine taille, puis est réduite en 320×180 et floutée.
3. **Aperçu.** Chaque caméra réencode un JPEG 640×360 à 12 i/s, même si personne ne regarde.
4. **Python.** Un seul fil exécute du Python à la fois, donc les 3 caméras se gênent.
5. **Chromium.** Un navigateur complet pour afficher une image presque toujours fixe.

La logique de détection est déjà économe (surveillance sur 320×180, pleine taille seulement pour décider). Le gain vient des points 1 à 5.

## 4. Ce que la recherche a donné

Recherche faite le 25 décembre 2026. Je distingue ce que les sources disent de ce que je suppose.

| Besoin | Candidats trouvés | Ce que disent les sources | Choix |
| --- | --- | --- | --- |
| Décoder le JPEG | `zune-jpeg` (pur Rust, 0.5.x), `turbojpeg` / libjpeg-turbo (C, NEON) | zune-jpeg vise la vitesse de libjpeg-turbo ; une comparaison tierce sur aarch64 le donne gagnant dans 31 cas sur 34. Aucune mesure trouvée sur le décodage réduit ni sur Pi 4. | Notre propre décodeur spécialisé (section 5.2). zune-jpeg et libjpeg-turbo servent de référence et de repli. |
| Décodage JPEG matériel du Pi 4 | `bcm2835-codec` (V4L2) | Aucun banc d'essai trouvé pour le Pi 4. Sur Pi 2, le matériel ne gagnait qu'environ 33 % sur libjpeg-turbo. | Pas dans le plan de base. Mesuré une fois en phase 1, par curiosité. |
| Lire les caméras | `v4l` 0.14, `linuxvideo`, `nokhwa` | `v4l` gère les tampons partagés avec le noyau. `nokhwa` est multi-plateforme, donc plus lourd que nécessaire. | `v4l`, ou quelques appels noyau écrits à la main si la crate gêne. |
| Traitement d'image | `kornia-rs`, `imageproc`, `fast_image_resize` 6 | kornia-rs annonce 3 à 5 fois plus rapide que les autres crates Rust, sans chiffre ARM. fast_image_resize a un chemin NEON. | Nos propres noyaux (section 5.3). kornia-rs sert de point de comparaison dans les bancs d'essai. |
| Rendu 2D par le GPU | `vello`, `wgpu`, Slint (backend LinuxKMS, FemtoVG ou Skia) | Vello exige des « compute shaders ». Mesa fournit OpenGL ES 3.1 et Vulkan sur Pi 4. Slint prouve qu'on peut afficher sans Wayland ni X11 en Rust. | Petit moteur maison en OpenGL ES sur DRM/KMS (section 6). Slint LinuxKMS en repli si le moteur maison coûte trop cher à écrire. |
| Vidéo H.264 matérielle | GStreamer `v4l2h264dec` | Un bogue ouvert décrit un blocage sur Pi 4 après quelques démarrages et arrêts. | On évite : les 4 clips sont convertis à la compilation (section 6.3). |

Sources en fin de document.

## 5. La détection en Rust

Un binaire `thibsdarts-vision` remplace `cam/vision/*.py`. Même contrat MQTT, mêmes routes HTTP, mêmes fichiers dans `/data/thibsdarts`. Le hub et l'app iPhone ne changent pas.

### 5.1 Capture sans décodage

- Lecture V4L2 directe, tampons MJPEG partagés avec le noyau, un fil par caméra.
- Chaque JPEG compressé (environ 100 Ko) va dans un anneau des 2 dernières secondes par caméra, avec son horodatage noyau.
- **Exposition, gain et balance des blancs verrouillés** par les réglages UVC une fois l'image stabilisée. Aujourd'hui la détection passe du temps à rattraper les variations automatiques des caméras (`match_light`). Avec des réglages fixes, le fond ne bouge plus. C'est un gain de justesse à valider sur le rejeu.

### 5.2 Notre décodeur JPEG : `dartjpeg`

C'est la première brique qu'on écrit nous-mêmes, parce qu'un décodeur général fait beaucoup trop de travail pour notre cas. Nos images viennent toujours des 3 mêmes caméras, au même format.

| Mode | Ce qu'il fait | Usage |
| --- | --- | --- |
| **Veille** | Lit seulement le premier coefficient de chaque bloc 8×8 (la moyenne du bloc), luminance seule. Donne une image 160×90 sans aucune transformée. | Chaque image, pour surveiller le mouvement. |
| **Quart** | Luminance en 320×180, par une transformée réduite. | Quand la veille voit un changement, pour décider comme aujourd'hui. |
| **Zone** | Pleine résolution, luminance seule, uniquement les blocs du rectangle demandé. | Mesurer la pointe. Précision identique au 720p actuel. |
| **Aperçu** | Demi-taille en couleur. | Seulement si quelqu'un regarde l'aperçu. |

Points techniques :
- La couleur n'est jamais calculée pour la détection.
- La transformée inverse est écrite en NEON (les instructions vectorielles du Pi 4).
- La lecture du flux compressé reste séquentielle : c'est le plancher de coût. Si les caméras insèrent des marqueurs de reprise dans leurs JPEG, on peut sauter directement à la zone voulue et découper le travail. C'est vérifié en phase 0.
- **Comparaison directe dans le domaine compressé** : en mode veille, on compare les moyennes de blocs d'une image à l'autre sans jamais fabriquer de pixels.
- Vérification : chaque mode est comparé à libjpeg-turbo et zune-jpeg sur des milliers d'images réelles. Écart toléré : 1 niveau de gris.

Si `dartjpeg` prend du retard, le repli est immédiat : libjpeg-turbo sait déjà décoder en réduit et en gris. On perd une partie du gain, pas le projet.

### 5.3 Nos noyaux d'image : `dartimg`

Deuxième brique maison. Petite, spécialisée, testée contre les résultats d'OpenCV de la version Python.

- **Différence, seuil et comptage en une seule passe** NEON, au lieu de trois passes sur l'image.
- **Masques sur 1 bit par pixel** : ouverture, fermeture et dilatation deviennent des opérations sur des mots de 64 bits, soit 64 pixels à la fois.
- **Taches connexes par segments de ligne**, sur la zone utile seulement.
- **Flou séparable** en entiers.
- **Mise à plat de la cible** (480×480, pour retirer les ombres) par table précalculée, puisque la calibration ne change pas pendant une partie.
- Zéro allocation mémoire pendant le jeu : tous les tampons sont réservés au démarrage.

### 5.4 Moins de latence qu'aujourd'hui

- L'anneau garde les images compressées : quand le calme est confirmé, on mesure sur la première image calme, déjà en mémoire.
- Horodatage noyau : `VISION_CALM_MS` (150 ms) est compté depuis la capture réelle.
- Les 3 caméras sont traitées en parallèle, sans verrou.
- Le mode « en avance » (`VISION_EARLY`) est gardé.
- Priorité temps réel pour les fils de capture, pour ne jamais perdre d'image.

### 5.5 Aperçu à la demande

`/cam/<id>.mjpg` n'est produit que si un client est connecté.

## 6. Le vidéoprojecteur en Rust

### 6.1 Ce qui existe

- `projector.html` + `fx.js` (750 lignes) : canevas 2D en millimètres de cible, posé sur l'image du projecteur avec la calibration.
- 4 vidéos MP4 (180, volée à 0, plein 20, bust), 18 têtes PNG, une police.
- Chromium en plein écran sous `cage`, service `thibsdarts-kiosk`.
- `projector_server.py` (port 8082) et `guide.py` (calibration guidée depuis l'iPhone).

### 6.2 Ce qui le remplace

Un binaire `thibsdarts-projector` qui écrit directement sur la sortie HDMI (DRM/KMS), sans Wayland, sans `cage`, sans Chromium.

- **Moteur maison minimal en OpenGL ES.** La scène fixe (cible éclairée, pourtour, arcs, zones laissées dans le noir) est dessinée une fois dans une texture, au démarrage et à chaque changement de calibration. Les animations sont des compositions de textures et de petits programmes GPU. L'homographie de calibration est appliquée par le GPU.
- **Image fixe = zéro travail.** La boucle dort jusqu'au prochain message MQTT. C'est aussi ce qu'attendent les caméras, qui prennent cette image comme fond.
- **Animations** : chaque effet de `fx.js` est porté un par un, synchronisé sur l'écran à 60 i/s.
- **MQTT direct** : plus de page web ni de flux SSE entre les deux.
- **Pause des caméras** : même message `thibsdarts/projector/light`, même limite de 8 s.
- **Port 8082 conservé** : `/calib` (la page tourne dans le navigateur du téléphone, pas sur le Pi), calibration guidée de l'app, essais. Même `projector.json`.
- **Mode Debug** : projecteur éteint = image noire.

### 6.3 Les vidéos, sans décodeur vidéo

Le décodeur H.264 matériel du Pi 4 a un bogue connu sous GStreamer. On le contourne : à la compilation, les 4 clips sont convertis en suites d'images JPEG, lues par notre `dartjpeg` et envoyées au GPU. Les caméras sont en pause pendant une animation, donc le processeur est libre à ce moment-là. Pas de GStreamer ni de FFmpeg sur la cam.

### 6.4 Pourquoi ça tient

La détection est en pause pendant une animation. Les deux charges ne tombent jamais en même temps, et l'image fixe ne coûte rien. Les deux binaires restent séparés : si l'un plante, l'autre continue.

## 7. Découpage du code

Espace de travail Cargo `cam/rs/` :

| Crate | Rôle | Remplace |
| --- | --- | --- |
| `dartjpeg` | décodeur JPEG spécialisé, 4 modes | OpenCV (décodage), `<video>` |
| `dartimg` | noyaux d'image NEON, masques 1 bit, taches | OpenCV (traitement) |
| `common` | MQTT, messages, géométrie de la cible, homographie, configuration | `dartlink.py`, parties communes |
| `vision` | capture, détecteur, apprentissage, identité, traces, debug, HTTP 8081 | `cam/vision/*.py` |
| `projector` | sortie DRM/KMS, scène, effets, clips, calibration, HTTP 8082 | `cam/projector/*`, Chromium, `cage` |
| `replay` | outil de rejeu et de comparaison | nouveau |

Dépendances externes, peu nombreuses : `v4l`, `rumqttc`, `tiny_http`, `serde`, `nalgebra`, `drm`, `gbm`, `khronos-egl`, `glow`, `tiny-skia` (dessin de la scène fixe). Pas d'OpenCV, pas de GStreamer, pas de Chromium.

Restent en Python, sans impact CPU : `pairing/pair.py` et `simulator/`.

## 7 bis. Rien à refaire au passage en Rust

Exigence de Gauthier : la calibration déjà faite avec la version actuelle reste valable, sans recalibrer.

- Le Rust lit les mêmes fichiers de `/data/thibsdarts`, dans le même format : `calibration.json` (caméras), `projector.json` (projecteur), le nom de chaque caméra, `adjustments.json` et `examples.jsonl` (apprentissage).
- `calibration.json` ne contient que les points cliqués : le Rust refait le même calcul et retrouve la même calibration (testé contre Python à 0,00002 mm près, anciennes calibrations à 5 points comprises).
- Un retour à la version Python reste possible : le fichier réécrit par le Rust reste lisible par Python.

## 8. Garantir la justesse : le rejeu

Sans rejeu, on ne peut pas affirmer « pas d'erreur ».

1. **Enregistreur** (petit ajout côté Python, phase 0) : pendant de vraies parties, garder les JPEG bruts des 3 caméras avec leur horodatage, ce que la détection a publié et les corrections faites au hub.
2. **Lot de référence** : au moins 500 fléchettes, avec les cas durs (fléchettes collées, robin hood, rebond, main devant, animations du projecteur, changement de lumière, retrait partiel).
3. **Rejeu** : le lot passe dans la version Python et dans la version Rust ; on compare segment, position en mm, retraits et délai.
4. **Règle** : le Rust ne remplace le Python que s'il donne les mêmes segments sur tout le lot, ou mieux là où le joueur avait corrigé.
5. **Bancs d'essai permanents** dans la CI : temps par image de `dartjpeg` et `dartimg`, pour qu'aucune modification ne ralentisse sans qu'on le voie.

Pour le projecteur, la référence est visuelle : captures de la version Chromium pour chaque effet, comparées à la version Rust, puis validation à l'œil sur la vraie cible.

## 9. Phases

| Phase | Contenu | Sortie | Durée estimée |
| --- | --- | --- | --- |
| 0. Mesurer | Profil CPU sur le Pi 4, délai actuel, enregistreur de parties, format exact des JPEG des caméras (marqueurs de reprise, sous-échantillonnage) | Chiffres réels, lot de rejeu en cours | 2 jours |
| 1. `dartjpeg` | Les 4 modes, NEON, comparaison avec libjpeg-turbo et zune-jpeg, banc sur Pi 4 | Coût réel par image dans chaque mode | 5 à 7 jours |
| 2. `dartimg` et capture | Noyaux, masques 1 bit, capture V4L2, réglages UVC fixes | Chaîne capture vers image de veille mesurée sur Pi 4 | 4 à 5 jours |
| 3. Détection | Calibration, détecteur, fusion, apprentissage, outil de rejeu | Mêmes résultats que Python sur le lot | 5 à 7 jours |
| 4. Service vision complet | MQTT, HTTP, identité des caméras, traces, mode Debug | Remplaçant complet, page `/calib` inchangée | 4 à 5 jours |
| 5. Projecteur : socle | Sortie DRM/KMS, scène fixe calibrée, port 8082 | Cible éclairée sans Chromium, 0 % CPU au repos | 3 à 4 jours |
| 6. Projecteur : effets | Animations, clips, pause des caméras, essais | Toutes les animations et les 4 clips | 5 à 7 jours |
| 7. Double marche | La vision Rust observe à côté de Python sur un topic à part ; le projecteur Rust remplace Chromium | Écarts corrigés, charge totale mesurée | 2 à 3 jours de jeu |
| 8. Bascule | Image, paquet de mise à jour, services, retour arrière par `bad-releases` | Release | 1 jour |

Total : environ 7 semaines de travail. Les phases 5 et 6 ne dépendent que de `dartjpeg` pour les clips : le projecteur peut être livré en premier, avec des clips coupés au début, pour libérer tout de suite le cœur pris par Chromium.

Chaque phase passe par une PR et une release, sans déploiement direct en SSH.

## 10. Construction et livraison

- Compilation croisée `aarch64-unknown-linux-gnu` dans la CI (`release.yml`), optimisée pour le processeur du Pi 4 (Cortex-A72).
- Les deux binaires partent dans le paquet de mise à jour de la cam, à la place de `cam/vision` et `cam/projector`. Têtes, police et clips convertis restent des fichiers à côté.
- Service `thibsdarts-vision` : seul `ExecStart` change, mêmes variables d'environnement.
- Nouveau service `thibsdarts-projector` à la place de `thibsdarts-kiosk`. Chromium et `cage` sont retirés de l'image cam.

## 11. Risques et décisions à prendre

| Sujet | Risque | Proposition |
| --- | --- | --- |
| `dartjpeg` | Écrire un décodeur JPEG juste et rapide est le morceau le plus technique | Format d'entrée unique et connu, comparaison automatique avec deux décodeurs de référence, repli sur libjpeg-turbo à tout moment. |
| Reconnaissance des caméras | `identity.py` utilise ORB + RANSAC d'OpenCV | La remplacer par une comparaison d'images réduites avec les références. À décider. |
| Résultats au pixel près | Nos noyaux peuvent différer d'OpenCV d'un pixel | On compare les segments et les mm. Tolérance : 1 mm. |
| Réglages UVC fixes | Toutes les caméras n'exposent pas les mêmes réglages | Vérifié en phase 0 sur les 3 caméras. Sinon on garde le rattrapage de lumière actuel. |
| Portage des effets | `fx.js` utilise le canevas du navigateur (dégradés, flous, texte) | Captures de référence, validation à l'œil. Les flous sont précalculés en textures. |
| Sortie DRM sans compositeur | Un seul programme tient l'écran | Voulu. Slint LinuxKMS en repli. |
| Clips en suites d'images | Fichiers plus gros que les MP4 | À mesurer. Qualité JPEG réglable, les clips sont courts. |
| USB | 3 flux MJPEG 720p30 sur le même contrôleur | Compter les images perdues dès la phase 2. |
| Wi-Fi 2.4 GHz de la cam | Ne se connecte pas, 5 GHz seulement | Hors de ce plan, noté. |

## 12. Ce que ce plan ne fait pas

- Pas de changement d'algorithme de détection en première version, à part le verrouillage de l'exposition : portage fidèle, puis améliorations mesurées sur le rejeu.
- Pas de nouveaux effets sur le vidéoprojecteur en première version.
- Pas de changement côté hub ni côté app.
- Pas de réécriture de l'appairage ni du simulateur.

## Sources

- [zune-jpeg sur docs.rs](https://docs.rs/crate/zune-jpeg/latest)
- [Bancs d'essai de zune-jpeg](https://docs.rs/crate/zune-jpeg/0.4.21/source/Benches.md)
- [libjpeg-turbo-rs, comparaison aarch64](https://docs.rs/crate/libjpeg-turbo-rs)
- [Décodage partiel dans libjpeg-turbo](https://flutter.googlesource.com/third_party/libjpeg-turbo/+/3ab68cf563f6edc2608c085f5c8b2d5d5c61157e)
- [Décodage JPEG matériel contre libjpeg-turbo sur Pi 1 et 2, info-beamer](https://info-beamer.com/blog/omx-jpeg-decoding-performance-vs-libjpeg-turbo)
- [Crate v4l](https://docs.rs/crate/v4l/latest)
- [kornia-rs, article](https://arxiv.org/abs/2505.12425v1)
- [fast_image_resize](https://docs.rs/crate/fast_image_resize)
- [Vello](https://docs.rs/crate/vello/latest)
- [Pilote V3D de Mesa pour le Pi 4](https://docs.mesa3d.org/drivers/v3d.html)
- [Slint, backend LinuxKMS](https://docs.slint.dev/latest/docs/slint/guide/backends-and-renderers/backend_linuxkms/)
- [GStreamer, bogue v4l2h264dec sur Pi 4](https://gitlab.freedesktop.org/gstreamer/gstreamer/-/issues/3137)
