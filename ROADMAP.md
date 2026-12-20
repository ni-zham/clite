# Roadmap

Pekerjaan yang diketahui masih terbuka.

## Uji di perangkat nyata

- Aplikasi Android, di perangkat fisik dan emulator.
- Tool `computer` dan aplikasi desktop di Wayland.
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
