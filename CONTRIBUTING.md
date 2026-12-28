# Berkontribusi

Terima kasih sudah mau membantu C-lite. Dokumen ini menjelaskan cara menyiapkan lingkungan,
pemeriksaan yang harus lulus, dan aturan yang dipakai repositori ini.

## Menyiapkan lingkungan

- Rust 1.97 atau lebih baru (CI memakai 1.97), dengan komponen `rustfmt` dan `clippy`.
- Node 22 atau lebih baru, hanya bila mengubah dashboard (`apps/web`, `apps/shared`).
- Opsional: Tesseract dan Poppler untuk mencoba OCR; Xvfb, openbox dan xdotool untuk
  `scripts/uji-layar-x11.sh`.

```bash
git clone https://github.com/ni-zham/clite.git
cd clite
cargo build
cargo run -p clite-cli -- --provider mock      # TUI tanpa API key
```

Agar tidak menyentuh data Anda sendiri saat mencoba, arahkan home ke folder sementara:
`CLITE_RUST_HOME=/tmp/clite-dev cargo run -p clite-cli`.

## Pemeriksaan yang harus lulus

Sama dengan yang dijalankan CI (`.github/workflows/ci.yml`):

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Bila mengubah dashboard:

```bash
cd apps && npm ci && npm test && npm run typecheck && npm run build
```

Hasil `npm run build` (`crates/clite-server/static`) ikut di-commit; sebuah tes Rust memeriksa
hash sumbernya.

## Aturan perubahan

- **Perintah CLI dan slash command.** Definisinya ada di `crates/clite-cli/src/cli.rs` (dan modul
  subperintahnya) serta `crates/clite-agent/src/slash.rs`. Setelah mengubahnya, jalankan
  `scripts/gen-cli-reference.sh` untuk menulis ulang `docs/referensi/cli.md`, lalu tambahkan atau
  ubah barisnya di bagian [Referensi perintah](README.md#referensi-perintah) README. Tes
  `crates/clite-cli/tests/cli_reference.rs` gagal sampai keduanya sesuai.
- **Kunci config.** Nilai bawaan ada di `crates/clite-core/src/defaults.yaml`; jelaskan kunci baru
  di `docs/referensi/konfigurasi.md`.
- **Perilaku yang terlihat pengguna.** Catat di bagian `Unreleased` pada [CHANGELOG.md](CHANGELOG.md).
- **Tes.** Setiap perbaikan bug datang dengan tes yang gagal tanpa perbaikannya. Tes tidak boleh
  memanggil jaringan atau model sungguhan; pakai provider `mock` dan server tiruan seperti tes
  yang sudah ada. Tes yang butuh perangkat khusus diberi `#[ignore = "alasan"]`.
- **Rahasia.** Jangan commit API key, token, atau isi `.env`, juga di fixture tes.
- **Tampilan.** TUI, dashboard dan aplikasi memakai gaya sendiri yang tenang; hindari tampilan
  generik (gradasi ungu atau biru bawaan, emoji dekoratif).

## Bahasa

- Dokumentasi untuk pengguna (`README.md`, `docs/`) ditulis dalam bahasa Indonesia.
- Kode, komentar, pesan commit, dan teks `--help` ditulis dalam bahasa Inggris.

## Commit dan pull request

- Satu commit untuk satu perubahan yang utuh. Judul commit dalam kalimat perintah bahasa
  Inggris, tanpa titik di akhir, misalnya `Step the permission mode without the deprecated
  fetch_update`.
- Kerjakan di branch sendiri dan buka pull request ke `main`. Isi template pull request,
  termasuk daftar periksanya.
- CI harus hijau sebelum merge.

## Struktur

Peta crate dan alur satu giliran ada di [docs/rancangan/arsitektur.md](docs/rancangan/arsitektur.md).
