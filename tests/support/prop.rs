#![allow(dead_code)]
//! Deterministic, zero-dependency property-testing and shrinking harness.
//!
//! Replay any failure with `RADIO_PROP_SEED=<seed> cargo test <test_name>`.
use rand::{Rng, SeedableRng, rngs::StdRng};
use std::fmt::Debug;

pub const DEFAULT_SEED: u64 = 0x5241_4449_4F50_524F; // "RADIOPRO"

pub fn seed_for(name: &str) -> u64 {
    if let Ok(raw) = std::env::var("RADIO_PROP_SEED")
        && let Ok(parsed) = raw.parse::<u64>()
    {
        return parsed;
    }
    // FNV-1a mix of test name with DEFAULT_SEED for deterministic per-test coverage.
    let mut hash = DEFAULT_SEED ^ 0xcbf2_9ce4_8422_2325;
    for byte in name.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

pub trait Shrink: Sized {
    fn shrink(&self) -> Vec<Self> {
        Vec::new()
    }
}

impl Shrink for bool {
    fn shrink(&self) -> Vec<Self> {
        if *self { vec![false] } else { vec![] }
    }
}

impl Shrink for char {}

macro_rules! impl_int_shrink {
    ($($ty:ty),+) => {
        $(
            impl Shrink for $ty {
                fn shrink(&self) -> Vec<Self> {
                    if *self == 0 {
                        return vec![];
                    }
                    let mut out = vec![0];
                    let mut step = *self / 2;
                    while step != 0 {
                        out.push(*self - step);
                        step /= 2;
                    }
                    out
                }
            }
        )+
    };
}
impl_int_shrink!(u8, u16, u32, u64, usize, i8, i16, i32, i64, isize);

impl Shrink for String {
    fn shrink(&self) -> Vec<Self> {
        if self.is_empty() {
            return vec![];
        }
        let mut out = vec![String::new()];
        let boundaries: Vec<usize> = self
            .char_indices()
            .map(|(i, _)| i)
            .chain(std::iter::once(self.len()))
            .collect();
        let chars = boundaries.len() - 1;
        if chars > 1 {
            let mid = boundaries[chars / 2];
            out.push(self[..mid].to_owned());
            out.push(self[mid..].to_owned());
            out.push(self[..boundaries[chars - 1]].to_owned());
            out.push(self[boundaries[1]..].to_owned());
        }
        out
    }
}

impl<T: Clone + Shrink> Shrink for Vec<T> {
    fn shrink(&self) -> Vec<Self> {
        if self.is_empty() {
            return vec![];
        }
        let mut out = vec![Vec::new()];
        let n = self.len();
        if n > 1 {
            out.push(self[..n / 2].to_vec());
            out.push(self[n / 2..].to_vec());
            out.push(self[..n - 1].to_vec());
            out.push(self[1..].to_vec());
        }
        for i in 0..n.min(16) {
            for smaller in self[i].shrink().into_iter().take(2) {
                let mut candidate = self.clone();
                candidate[i] = smaller;
                out.push(candidate);
            }
        }
        out
    }
}

impl<A: Clone + Shrink, B: Clone + Shrink> Shrink for (A, B) {
    fn shrink(&self) -> Vec<Self> {
        let mut out = Vec::new();
        for a in self.0.shrink().into_iter().take(4) {
            out.push((a, self.1.clone()));
        }
        for b in self.1.shrink().into_iter().take(4) {
            out.push((self.0.clone(), b));
        }
        out
    }
}

impl<A: Clone + Shrink, B: Clone + Shrink, C: Clone + Shrink> Shrink for (A, B, C) {
    fn shrink(&self) -> Vec<Self> {
        let mut out = Vec::new();
        for a in self.0.shrink().into_iter().take(3) {
            out.push((a, self.1.clone(), self.2.clone()));
        }
        for b in self.1.shrink().into_iter().take(3) {
            out.push((self.0.clone(), b, self.2.clone()));
        }
        for c in self.2.shrink().into_iter().take(3) {
            out.push((self.0.clone(), self.1.clone(), c));
        }
        out
    }
}

impl<A: Clone + Shrink, B: Clone + Shrink, C: Clone + Shrink, D: Clone + Shrink> Shrink
    for (A, B, C, D)
{
    fn shrink(&self) -> Vec<Self> {
        let mut out = Vec::new();
        for a in self.0.shrink().into_iter().take(2) {
            out.push((a, self.1.clone(), self.2.clone(), self.3.clone()));
        }
        for b in self.1.shrink().into_iter().take(2) {
            out.push((self.0.clone(), b, self.2.clone(), self.3.clone()));
        }
        for c in self.2.shrink().into_iter().take(2) {
            out.push((self.0.clone(), self.1.clone(), c, self.3.clone()));
        }
        for d in self.3.shrink().into_iter().take(2) {
            out.push((self.0.clone(), self.1.clone(), self.2.clone(), d));
        }
        out
    }
}

impl<A: Clone + Shrink, B: Clone + Shrink, C: Clone + Shrink, D: Clone + Shrink, E: Clone + Shrink>
    Shrink for (A, B, C, D, E)
{
    fn shrink(&self) -> Vec<Self> {
        let mut out = Vec::new();
        for a in self.0.shrink().into_iter().take(2) {
            out.push((
                a,
                self.1.clone(),
                self.2.clone(),
                self.3.clone(),
                self.4.clone(),
            ));
        }
        for b in self.1.shrink().into_iter().take(2) {
            out.push((
                self.0.clone(),
                b,
                self.2.clone(),
                self.3.clone(),
                self.4.clone(),
            ));
        }
        for c in self.2.shrink().into_iter().take(2) {
            out.push((
                self.0.clone(),
                self.1.clone(),
                c,
                self.3.clone(),
                self.4.clone(),
            ));
        }
        for d in self.3.shrink().into_iter().take(2) {
            out.push((
                self.0.clone(),
                self.1.clone(),
                self.2.clone(),
                d,
                self.4.clone(),
            ));
        }
        for e in self.4.shrink().into_iter().take(2) {
            out.push((
                self.0.clone(),
                self.1.clone(),
                self.2.clone(),
                self.3.clone(),
                e,
            ));
        }
        out
    }
}

/// Run `cases` generated inputs through `property`. On the first failure (Err),
/// automatically shrink the failing value to a minimal counterexample and panic
/// with the replay seed, case index, original error, and minimized input.
pub fn check<T>(
    name: &str,
    cases: usize,
    mut generate: impl FnMut(&mut StdRng, usize) -> T,
    mut property: impl FnMut(&T) -> Result<(), String>,
) where
    T: Debug + Shrink,
{
    let seed = seed_for(name);
    let mut rng = StdRng::seed_from_u64(seed);
    for case in 0..cases {
        let value = generate(&mut rng, case);
        if let Err(mut err) = property(&value) {
            let mut best = value;
            let mut shrinks = 0usize;
            for _ in 0..64 {
                let mut improved = false;
                for candidate in best.shrink() {
                    if let Err(next_err) = property(&candidate) {
                        best = candidate;
                        err = next_err;
                        shrinks += 1;
                        improved = true;
                        break;
                    }
                }
                if !improved {
                    break;
                }
            }
            panic!(
                "property `{name}` failed (seed={seed}, case={case}, shrinks={shrinks}): {err}\nminimal counterexample: {best:#?}"
            );
        }
    }
}

/// Rich adversarial Unicode alphabet including ASCII, CJK, combining marks,
/// ZWJ emoji sequences, flags, multibyte whitespace, and C0/C1/CSI controls.
pub const UNICODE_ATOMS: &[&str] = &[
    "a",
    "Z",
    "0",
    " ",
    "\t",
    "\n",
    "\r\n",
    "\u{0000}",
    "\u{001b}[31m",
    "\u{001b}]0;title\u{0007}",
    "\u{007f}",
    "\u{0085}",
    "\u{009b}2J",
    "\u{00a0}",
    "\u{200b}",
    "\u{3000}",
    "é",
    "e\u{0301}",
    "-\u{0301}",
    "❤\u{fe0f}",
    "❤\u{001b}\u{fe0f}",
    "中",
    "文",
    "上海",
    "👨\u{200d}👩\u{200d}👧",
    "🇨🇳",
    "👍🏽",
    "://",
    "/",
    "?",
    "&",
    "=",
    "%",
    ".",
    "-",
    "_",
    "<",
    ">",
    "\"",
    "'",
];

pub fn gen_unicode(rng: &mut StdRng, max_atoms: usize) -> String {
    let n = rng.random_range(0..=max_atoms);
    let mut s = String::new();
    for _ in 0..n {
        s.push_str(UNICODE_ATOMS[rng.random_range(0..UNICODE_ATOMS.len())]);
    }
    s
}

pub fn gen_printable_unicode(rng: &mut StdRng, max_atoms: usize) -> String {
    const SAFE: &[&str] = &[
        "a",
        "b",
        "z",
        "0",
        "9",
        " ",
        "é",
        "e\u{0301}",
        "-\u{0301}",
        "❤\u{fe0f}",
        "中",
        "文",
        "上海",
        "👨\u{200d}👩\u{200d}👧",
        "🇨🇳",
        "👍🏽",
        "\u{200b}",
        "\u{3000}",
        "\u{00a0}",
        "/",
        "?",
        "&",
        "=",
        "-",
        "_",
        ".",
    ];
    let n = rng.random_range(0..=max_atoms);
    let mut s = String::new();
    for _ in 0..n {
        s.push_str(SAFE[rng.random_range(0..SAFE.len())]);
    }
    s
}

pub fn gen_ascii_ident(rng: &mut StdRng, min_len: usize, max_len: usize) -> String {
    const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789-_";
    let n = rng.random_range(min_len..=max_len);
    (0..n)
        .map(|_| CHARS[rng.random_range(0..CHARS.len())] as char)
        .collect()
}
