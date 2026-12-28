## Ringkasan

<!-- Apa yang berubah dan kenapa. Sebutkan issue yang ditutup, misalnya "Menutup #12". -->

## Sebelum dan sesudah

<!-- Perilaku yang terlihat pengguna sebelum dan sesudah perubahan ini. Tulis "tidak ada" bila murni internal. -->

## Cara menguji

<!-- Perintah atau langkah yang Anda jalankan. -->

## Daftar periksa

- [ ] `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, dan `cargo test --workspace` lulus
- [ ] Perintah CLI atau slash command berubah: `scripts/gen-cli-reference.sh` dijalankan dan README diperbarui
- [ ] `apps/web` atau `apps/shared` berubah: `npm run build` dijalankan dan hasilnya ikut di-commit
- [ ] Kunci config baru atau berubah: `docs/referensi/konfigurasi.md` diperbarui
- [ ] Perubahan yang terlihat pengguna dicatat di `CHANGELOG.md` (bagian Unreleased)
