# Roadmap

Pekerjaan yang diketahui masih terbuka.

## Uji di perangkat nyata

- Aplikasi Android, di perangkat fisik dan emulator.
- Tool `computer` dan aplikasi desktop di Wayland.
- Belajar dari contoh (`computer` aksi `watch_start`/`watch_stop`): sudah diuji di X11 virtual
  (`scripts/uji-layar-x11.sh`), belum di layar fisik, Wayland, Windows dan macOS. Deteksi kotak
  password lewat aksesibilitas platform belum diuji (yang diuji: judul jendela).
- Graf relasi dan model kebiasaan dengan model dan data sungguhan: seberapa rapi konsolidasi
  mengisi relasi, dan apakah waktu inisiatif yang dipelajari terasa pas.
- Windows.
- macOS.

## OCR otomatis

- Belum dicoba dengan model OCR sungguhan (hanya model tiruan di tes) dan belum di Windows atau
  macOS; Tesseract dan Poppler sudah dicoba di Linux.
- Biaya panggilan model OCR belum masuk hitungan pemakaian sesi.
- PDF hasil scan tanpa Poppler hanya terbaca bila halamannya berisi JPEG (bukan CCITT atau JBIG2).

## Rilis

- Build Windows dan macOS kini datang dari workflow Release (`.github/workflows/release.yml`) sebagai
  artifact. Yang tersisa: menerbitkan rilis GitHub dari artifact itu dan menandatangani binary
  (Windows, macOS).

## Konektor antar-agen

Yang belum ada dari [rancangan](docs/rancangan-konektor-antar-agen.md):

- Uji dengan Hermes sungguhan (A2A v1.0) lewat WireGuard dan Tailscale.
- Tugas masuk di proses worker tersendiri, dan tetap ada setelah restart.
- Hasil `a2a_send` dengan `wait: false` datang sebagai event, bukan hanya lewat `a2a_task`.
- Push notification, kartu agen bertanda tangan, mTLS.
- Pane tugas antar-agen di TUI.

