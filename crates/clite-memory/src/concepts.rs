//! Bilingual concept groups: the offline layer that links synonyms and Indonesian with English
//! (port of `agent/memory/concepts.py`).
//!
//! Neither keyword search nor the built-in hashing embedder knows that "mobil", "kendaraan"
//! and "car" mean the same thing. A query word that belongs to a group is expanded with the
//! other words of that group before searching. The table grows by adding groups to
//! `<home>/memories/concepts.txt` (one group per line, words separated by spaces; a multi-word
//! phrase is written with an underscore).

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use once_cell::sync::Lazy;

use crate::keywords::extract_keywords;

pub const CONCEPTS_FILENAME: &str = "concepts.txt";

const GROUPS: &str = "
car mobil kendaraan vehicle auto
motorcycle motor sepeda_motor
house home rumah tempat_tinggal
live living reside tinggal domisili berdomisili
office kantor workplace tempat_kerja
work job kerja pekerjaan bekerja
meeting meet sync rapat pertemuan diskusi
schedule jadwal agenda calendar kalender
deadline due jatuh_tempo tenggat batas_waktu
bill invoice tagihan faktur
pay payment bayar pembayaran
electricity listrik power pln
water air pdam
money uang dana budget anggaran
cost price harga biaya
salary gaji income pendapatan
report laporan
monthly bulanan per_bulan
weekly mingguan per_minggu
daily harian setiap_hari
yearly annual tahunan
quarterly kuartalan triwulan
sales penjualan revenue omzet
finance financial keuangan
language bahasa
indonesian indonesia bahasa_indonesia
english inggris bahasa_inggris
japanese jepang bahasa_jepang
learn learning study belajar mempelajari kursus
name nama called bernama
child kid anak
daughter anak_perempuan putri
son anak_laki putra
wife istri spouse pasangan
husband suami
mother mom ibu
father dad ayah bapak
friend teman kawan sahabat
pet peliharaan hewan_peliharaan
dog anjing
cat kucing
allergy allergic alergi
nut nuts peanut peanuts kacang
food makanan meal makan
recipe resep
doctor dokter
hospital rumah_sakit
medicine obat
vaccine vaccination vaksin imunisasi
password kata_sandi sandi passcode
wifi wi-fi internet jaringan network
phone hp ponsel handphone telepon
laptop notebook komputer computer pc
mobile android ios aplikasi_mobile
app application aplikasi
crash crashes error galat gagal failure fail
bug masalah issue problem
server peladen host
database db basis_data
backup cadangan
deploy deployment rilis release
alert alerts notification notifikasi peringatan
ticket tiket request permintaan
support dukungan helpdesk bantuan
design desain
team tim
manager atasan boss bos
customer pelanggan client klien
temperature suhu
celsius metric metrik
package_manager pnpm npm yarn
prefer preference suka lebih_suka preferensi
answer reply jawaban jawab balas
short brief singkat ringkas concise
long panjang detailed rinci
morning pagi
afternoon siang sore
evening night malam
today hari_ini
tomorrow besok
yesterday kemarin
week minggu
month bulan
year tahun
monday senin
tuesday selasa
wednesday rabu
thursday kamis
friday jumat
saturday sabtu
sunday minggu_hari ahad
city kota
address alamat
parking parked parkir diparkir
key kunci
birthday ulang_tahun
holiday vacation libur liburan cuti
travel trip perjalanan
flight penerbangan pesawat
hotel penginapan
car_park basement garasi garage
";

pub type ConceptIndex = HashMap<String, Vec<String>>;

fn words(line: &str) -> Vec<String> {
    line.split_whitespace().map(|w| w.replace('_', " ").to_lowercase()).collect()
}

fn build_index(extra: Option<&str>) -> ConceptIndex {
    let mut lines: Vec<&str> = GROUPS.trim().lines().collect();
    if let Some(extra) = extra {
        lines.extend(extra.lines().filter(|l| !l.trim().is_empty()));
    }
    let mut index: HashMap<String, BTreeSet<String>> = HashMap::new();
    for line in lines {
        let group = words(line);
        for word in &group {
            index.entry(word.clone()).or_default().extend(group.iter().cloned());
        }
    }
    index
        .into_iter()
        .map(|(word, group)| {
            let related = group.into_iter().filter(|w| *w != word).collect();
            (word, related)
        })
        .collect()
}

static BUILTIN: Lazy<Arc<ConceptIndex>> = Lazy::new(|| Arc::new(build_index(None)));
type CacheKey = (PathBuf, Option<std::time::SystemTime>);
type CacheSlot = (CacheKey, Arc<ConceptIndex>);
static CACHE: Lazy<Mutex<Vec<CacheSlot>>> = Lazy::new(Default::default);

/// The concept index: the built-in groups plus `<memories_dir>/concepts.txt` when given and
/// present. Re-read only when the file changes.
pub fn concept_index(memories_dir: Option<&Path>) -> Arc<ConceptIndex> {
    let Some(dir) = memories_dir else { return BUILTIN.clone() };
    let path = dir.join(CONCEPTS_FILENAME);
    let Ok(meta) = std::fs::metadata(&path) else { return BUILTIN.clone() };
    if !meta.is_file() {
        return BUILTIN.clone();
    }
    let key = (path.clone(), meta.modified().ok());
    let mut cache = CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((_, index)) = cache.iter().find(|(k, _)| *k == key) {
        return index.clone();
    }
    let extra = std::fs::read_to_string(&path).ok();
    let index = Arc::new(build_index(extra.as_deref()));
    cache.retain(|(k, _)| k.0 != key.0);
    if cache.len() >= 4 {
        cache.remove(0);
    }
    cache.push((key, index.clone()));
    index
}

/// `words` followed by related words from the concept groups, without duplicates. Multi-word
/// entries come back as phrases ("jatuh tempo"); keyword search splits them.
pub fn expand(index: &ConceptIndex, words: &[String], per_word: usize, limit: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for word in words {
        if !out.contains(word) {
            out.push(word.clone());
        }
    }
    for word in words {
        for related in index.get(word).map(|v| v.as_slice()).unwrap_or_default().iter().take(per_word) {
            if !out.contains(related) {
                out.push(related.clone());
                if out.len() >= limit {
                    return out;
                }
            }
        }
    }
    out
}

/// The query's topical words, their stems, and their concept-group relatives, as single words
/// ready for keyword search (at most 32).
pub fn query_terms(query: &str, memories_dir: Option<&Path>) -> Vec<String> {
    let index = concept_index(memories_dir);
    let words = extract_keywords(query, 10);
    let stems: Vec<String> = words.iter().map(|w| clite_providers::embeddings::stem(w)).collect();
    let mut seed = words.clone();
    seed.extend(stems.iter().filter(|s| !words.contains(s)).cloned());
    let mut expanded = expand(&index, &seed, 6, 24);
    for s in &stems {
        expanded.extend(index.get(s).map(|v| v.as_slice()).unwrap_or_default().iter().take(6).cloned());
    }
    let mut flat: Vec<String> = Vec::new();
    for term in expanded {
        for part in term.split_whitespace() {
            if part.chars().count() >= 3 && !flat.iter().any(|f| f == part) {
                flat.push(part.to_string());
            }
        }
    }
    flat.truncate(32);
    flat
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_link_indonesian_and_english() {
        let terms = query_terms("mobil kantor", None);
        assert!(terms.contains(&"car".to_string()), "{terms:?}");
        assert!(terms.contains(&"office".to_string()), "{terms:?}");
        let index = concept_index(None);
        assert_eq!(index["jatuh tempo"], vec!["batas waktu", "deadline", "due", "tenggat"]);
    }

    #[test]
    fn extra_groups_from_the_home() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!query_terms("gudang", Some(dir.path())).contains(&"warehouse".to_string()));
        std::fs::write(dir.path().join(CONCEPTS_FILENAME), "gudang warehouse depot\n").unwrap();
        let terms = query_terms("gudang", Some(dir.path()));
        assert!(terms.contains(&"warehouse".to_string()) && terms.contains(&"depot".to_string()));
    }

    #[test]
    fn expand_keeps_order_and_limit() {
        let index = concept_index(None);
        let out = expand(&index, &["car".to_string()], 2, 24);
        assert_eq!(out, vec!["car", "auto", "kendaraan"]);
        assert_eq!(expand(&index, &["car".to_string(), "house".to_string()], 6, 3).len(), 3);
    }
}
