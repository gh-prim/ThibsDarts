//! vision : la détection des fléchettes, portée de `cam/vision/detector.py`.
//!
//! Chaque module reprend une partie du détecteur Python et donne les mêmes résultats sur les
//! mêmes images (voir `tests/against_python.rs`) :
//! - `calib` : passage image <-> cible (mm) d'une caméra calibrée ;
//! - `calibrate` : la calibration à partir des points cliqués sur la cible ;
//! - `fitline` : droite robuste par un nuage de points (`cv2.fitLine`, DIST_HUBER) ;
//! - `dart` : la fléchette vue par une caméra, entre l'image de fond et l'image du moment ;
//! - `plane` : retrait de ce qui est à plat sur la cible (ombres du vidéoprojecteur) ;
//! - `store` : le fichier calibration.json de la version Python, relu tel quel ;
//! - `fuse` : position de la pointe à partir de plusieurs caméras ;
//! - `board` : quel segment de la cible est touché ;
//! - `learning` : les ajustements appris des corrections du joueur ;
//! - `identity` : reconnaître chaque caméra à sa vue, quel que soit le port USB ;
//! - `app` : le service entier (caméras, pages, hub, détection) ;
//! - `camera`, `v4l2` : les caméras USB, ouvertes seulement quand on les regarde ;
//! - `debugmode` : les photos de chaque décision, pour comprendre une erreur après coup ;
//! - `draw` : les repères dessinés sur les images (cible calibrée, fléchette vue par chaque caméra) ;
//! - `http` : le petit serveur HTTP de la page de calibration et de l'aperçu ;
//! - `mqtt` : le lien avec le hub ;
//! - `png` : lecture et écriture des PNG gris (masques des traces, images de référence) ;
//! - `traces` : ce que chaque caméra a capté des dernières fléchettes (écran Corriger du hub) ;
//! - `service` : le cœur du service (partie en cours, pauses du projecteur, messages au hub) ;
//! - `light` : comparaisons qui ignorent un changement de lumière d'ensemble.

// Les comparaisons niées (`!(x <= limite)`) sont voulues : une valeur non finie doit être refusée.
#![allow(clippy::neg_cmp_op_on_partial_ord)]

pub mod app;
pub mod board;
pub mod calib;
pub mod calibrate;
pub mod camera;
pub mod dart;
pub mod debugmode;
pub mod detector;
pub mod draw;
pub mod fitline;
pub mod fuse;
pub mod guide;
pub mod http;
pub mod identity;
pub mod json;
pub mod learning;
pub mod light;
pub mod linalg;
pub mod mqtt;
pub mod plane;
pub mod png;
pub mod projector;
pub mod service;
pub mod store;
pub mod traces;
pub mod v4l2;

pub use calib::Calibration;
pub use dart::{Dart, Finder, Reject};
pub use dartimg::Gray;
pub use detector::{Config, Detector, Event, Frames, Throw};
pub use fuse::{fuse, pair_agrees, Obs};

/// Écart de gris pour dire qu'un pixel a changé.
pub const DIFF_MIN: u8 = 28;
/// Taille mini d'une fléchette, en pixels pleine résolution.
pub const DART_MIN_AREA: u32 = 120;
pub const DART_MAX_AREA: u32 = 40000;
/// Trou maxi (px) entre deux morceaux d'une même fléchette, le long de son axe.
pub const PIECE_GAP: f64 = 60.0;
/// Au-delà (mm), la tache n'est ni sur la cible ni sur le surround.
pub const BOARD_LIMIT: f64 = 300.0;
