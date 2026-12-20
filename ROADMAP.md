# Roadmap

Pekerjaan yang diketahui masih terbuka.

## Uji di perangkat nyata

- Aplikasi Android, di perangkat fisik dan emulator.
- Tool `computer` dan aplikasi desktop di Wayland.
- Belajar dari contoh (`computer` aksi `watch_start`/`watch_stop`) di layar sungguhan: ambang
  perubahan layar dan jeda pointer baru diuji di layar tiruan; deteksi kotak password bergantung
  pada aksesibilitas platform.
- Graf relasi dan model kebiasaan dengan model dan data sungguhan: seberapa rapi konsolidasi
  mengisi relasi, dan apakah waktu inisiatif yang dipelajari terasa pas.
- Windows.
- macOS.

## Rilis

- Build Windows dan macOS kini datang dari workflow Release (`.github/workflows/release.yml`) sebagai
  artifact. Yang tersisa: menerbitkan rilis GitHub dari artifact itu dan menandatangani binary
  (Windows, macOS).
