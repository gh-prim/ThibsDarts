//! Taches d'un masque (composantes connexes, 8 voisins), à la manière de
//! `cv2.connectedComponentsWithStats(mask, connectivity=8)`.
//!
//! Le masque est d'abord réduit à ses segments horizontaux. Tout le reste travaille sur ces
//! segments : une fléchette de 2000 pixels tient en une centaine de segments.

use crate::Gray;

/// Segment horizontal de pixels allumés : ligne `y`, colonnes `x0..x1` (fin exclue).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub y: u32,
    pub x0: u32,
    pub x1: u32,
    /// Numéro de la tache, à partir de 1.
    pub label: u32,
}

/// Mesures d'une tache.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stat {
    pub area: u32,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    /// Centre de gravité.
    pub cx: f64,
    pub cy: f64,
}

/// Résultat : les segments (dans l'ordre de lecture) et les mesures par tache.
/// `stats[0]` est la tache numéro 1 : le fond n'est pas compté.
#[derive(Debug, Default)]
pub struct Components {
    pub runs: Vec<Run>,
    pub stats: Vec<Stat>,
    parent: Vec<u32>,
}

impl Components {
    pub fn new() -> Self {
        Self::default()
    }

    /// Nombre de taches.
    pub fn len(&self) -> usize {
        self.stats.len()
    }

    pub fn is_empty(&self) -> bool {
        self.stats.is_empty()
    }

    /// Mesures de la tache `label` (à partir de 1).
    pub fn stat(&self, label: u32) -> &Stat {
        &self.stats[label as usize - 1]
    }

    /// Appelle `f(x, y)` pour chaque pixel des taches retenues par `keep(label)`.
    pub fn for_each_pixel(&self, mut keep: impl FnMut(u32) -> bool, mut f: impl FnMut(u32, u32)) {
        for r in &self.runs {
            if keep(r.label) {
                for x in r.x0..r.x1 {
                    f(x, r.y);
                }
            }
        }
    }
}

fn find(parent: &mut [u32], mut i: u32) -> u32 {
    while parent[i as usize] != i {
        parent[i as usize] = parent[parent[i as usize] as usize];
        i = parent[i as usize];
    }
    i
}

/// Cherche les taches de `mask` (tout pixel non nul est allumé). Réutilise les tampons de `out`.
pub fn components(mask: &Gray, out: &mut Components) {
    out.runs.clear();
    out.stats.clear();
    out.parent.clear();
    let (w, h) = (mask.width, mask.height);
    let (mut prev, mut cur) = (0usize, 0usize); // début des segments de la ligne précédente / courante
    for y in 0..h {
        let row = mask.row(y);
        let start = out.runs.len();
        let mut x = 0;
        while x < w {
            // Saute les zéros, vite.
            match row[x..].iter().position(|&v| v != 0) {
                None => break,
                Some(d) => x += d,
            }
            let x0 = x;
            x += row[x..].iter().position(|&v| v == 0).unwrap_or(w - x);
            let id = out.runs.len() as u32;
            out.parent.push(id);
            out.runs.push(Run { y: y as u32, x0: x0 as u32, x1: x as u32, label: id });
        }
        // Relie aux segments de la ligne du dessus qui se touchent, diagonales comprises.
        let mut p = prev;
        for i in start..out.runs.len() {
            let (a0, a1) = (out.runs[i].x0, out.runs[i].x1);
            while p < cur && out.runs[p].x1 < a0 {
                p += 1;
            }
            let mut q = p;
            while q < cur && out.runs[q].x0 <= a1 {
                let (ra, rb) = (find(&mut out.parent, i as u32), find(&mut out.parent, q as u32));
                if ra != rb {
                    // La racine est toujours le segment le plus ancien : les numéros suivent l'ordre de lecture.
                    let (lo, hi) = (ra.min(rb), ra.max(rb));
                    out.parent[hi as usize] = lo;
                }
                q += 1;
            }
        }
        prev = start;
        cur = out.runs.len();
    }
    // Numéros définitifs, dans l'ordre de première apparition, et mesures.
    struct Acc {
        area: u64,
        x0: u32,
        y0: u32,
        x1: u32,
        y1: u32,
        sx: u64,
        sy: u64,
    }
    let mut acc: Vec<Acc> = Vec::new();
    for i in 0..out.runs.len() {
        let root = find(&mut out.parent, i as u32) as usize;
        let label = if root == i {
            acc.push(Acc { area: 0, x0: u32::MAX, y0: u32::MAX, x1: 0, y1: 0, sx: 0, sy: 0 });
            acc.len() as u32
        } else {
            out.runs[root].label
        };
        let r = &mut out.runs[i];
        r.label = label;
        let a = &mut acc[label as usize - 1];
        let n = (r.x1 - r.x0) as u64;
        a.area += n;
        a.x0 = a.x0.min(r.x0);
        a.x1 = a.x1.max(r.x1);
        a.y0 = a.y0.min(r.y);
        a.y1 = a.y1.max(r.y + 1);
        // Somme des colonnes x0..x1 : n * (x0 + x1 - 1) / 2, toujours entière.
        a.sx += n * (r.x0 as u64 + r.x1 as u64 - 1) / 2;
        a.sy += n * r.y as u64;
    }
    out.stats.extend(acc.iter().map(|a| Stat {
        area: a.area as u32,
        x: a.x0,
        y: a.y0,
        width: a.x1 - a.x0,
        height: a.y1 - a.y0,
        cx: a.sx as f64 / a.area as f64,
        cy: a.sy as f64 / a.area as f64,
    }));
}
