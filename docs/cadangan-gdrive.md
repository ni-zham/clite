# Cadangan pengaturan ke Google Drive

`/backup` di TUI (dan front-end lain yang menjalankan slash command) dan `clite-rust backup` di terminal
mencadangkan pengaturan home yang aktif ke Google Drive milikmu, lalu bisa memulihkannya di
mesin yang sama atau mesin baru.

## Apa yang ikut

| File | Ikut? | Catatan |
| --- | --- | --- |
| `config.yaml` | ya | Apa adanya, komentar ikut |
| `SOUL.md` | ya, bila ada | |
| `.env` | ya, bila passphrase diset | Dienkripsi (ChaCha20-Poly1305, kunci dari passphrase lewat PBKDF2-HMAC-SHA256, 600.000 putaran). Tanpa passphrase `.env` ditinggal, dan C-lite bilang begitu |
| `auth.json`, `mcp-auth.json` | tidak | Login OAuth terikat ke satu mesin; login ulang di mesin baru |
| sesi, memori, skill, log | tidak | Bukan pengaturan |

Satu cadangan adalah satu file JSON di folder **C-lite backups** di Drive. Yang terbaca tanpa
passphrase hanya isi `config.yaml`, `SOUL.md` dan *nama* kunci di `.env` (bukan nilainya), supaya
pemulihan bisa bilang apa yang akan berubah sebelum passphrase diketik. Passphrase tidak pernah
disimpan di cadangan, di file, atau di log. Kalau passphrase hilang, `.env` di cadangan tidak bisa
dibuka lagi.

## Menyiapkan sekali

C-lite memakai OAuth client Google milikmu sendiri, jadi tidak ada pihak ketiga di tengah.

1. Buka [Google Cloud console](https://console.cloud.google.com/), buat project.
2. Nyalakan **Google Drive API** untuk project itu.
3. Atur **OAuth consent screen** (tipe External sudah cukup) dan tambahkan akun Google-mu sebagai
   test user.
4. Buat **OAuth client ID** dengan tipe **Desktop app**. Untuk mesin tanpa browser (server), buat
   tipe **TVs and Limited Input devices** dan pakai `--device`.
5. Taruh di `<home>/.env`:

   ```
   GDRIVE_CLIENT_ID=1234567890-abc.apps.googleusercontent.com
   GDRIVE_CLIENT_SECRET=GOCSPX-...
   ```

6. Masuk dan set passphrase:

   ```bash
   clite-rust backup login              # browser terbuka; atau --device, --no-browser
   clite-rust backup passphrase set     # diketik dua kali, tidak tampil, disimpan di keyring OS
   ```

Izin yang diminta hanya `drive.file`: C-lite cuma melihat file yang ia buat sendiri, bukan isi Drive
lainnya. Token login disimpan di `<home>/auth.json` (hanya pemilik yang bisa baca) dengan nama
`google-drive`, seperti login OAuth lain, dan disamarkan di transkrip dan log.

Passphrase bisa juga diberikan lewat environment, `export CLITE_BACKUP_PASSPHRASE=...` sebelum
menjalankan clite-rust (berguna bila keyring OS tidak ada). Passphrase tidak pernah dibaca dari
file `.env`, karena `.env` itulah yang dienkripsi.

## Memakai

| Di TUI | Di terminal | Isi |
| --- | --- | --- |
| `/backup` | `clite-rust backup` | Status: client, login, passphrase, folder |
| `/backup now` | `clite-rust backup now` | Cadangkan sekarang (`--no-secrets`: tanpa `.env`) |
| `/backup list` | `clite-rust backup list` | Daftar cadangan, terbaru dulu, bernomor |
| `/backup restore 2` | `clite-rust backup restore 2` | Tampilkan apa yang akan berubah; belum ada yang ditulis |
| `/backup restore 2 --yes` | jawab `yes`, atau `--yes` | Pulihkan |
| `/backup logout` | `clite-rust backup logout` | Lupakan login Drive (cadangan di Drive tetap) |
| | `clite-rust backup login` | Masuk ke Google (butuh terminal) |
| | `clite-rust backup passphrase set\|clear` | Atur passphrase di keyring OS |

Cadangan bisa dipilih dengan nomornya di daftar atau nama filenya
(`clite-default-20261228-090301-a1b2.json`).

## Memulihkan

Pemulihan selalu dua langkah: pertama C-lite menampilkan file mana yang baru, sama, atau akan
ditimpa, dan berapa kunci `.env` yang akan diset. Baru setelah kamu bilang ya (`--yes` di TUI,
mengetik `yes` di terminal) file ditulis.

- Sebelum menimpa, salinan `config.yaml`, `SOUL.md` dan `.env` yang sekarang disimpan di
  `<home>/backups/pre-restore-<waktu>/` (hanya pemilik yang bisa baca).
- `config.yaml` dan `SOUL.md` ditulis persis seperti di cadangan. `config.yaml` yang rusak ditolak
  sebelum apa pun ditulis.
- Kunci di `.env` dari cadangan diset; kunci yang hanya ada di `.env` lokal tetap.
- Tanpa passphrase, `.env` dibiarkan; di terminal passphrase bisa diketik saat itu.
- Setelah pulih, jalankan `/reload` atau buka clite-rust lagi.

Agen sendiri tidak bisa memulihkan diam-diam: `clite-rust backup restore` lewat tool terminal
dianggap menimpa pengaturan, jadi selalu ditanyakan ke kamu, juga di mode auto. Membuat cadangan
(`backup now`) jalan tanpa ditanya di mode auto, seperti perubahan pengaturan lainnya.
