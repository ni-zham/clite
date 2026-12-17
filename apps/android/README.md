# c-lite AI — Android

Frontend Android native untuk backend C-lite di VPS. Di repo ini backend-nya `clite-rust serve`
(crate `clite-server`); protokolnya sama dengan backend Python (`/api/ws`, JSON-RPC versi 1,
token lewat `Authorization: Bearer`), jadi app tidak berubah selain warna. UI bergaya aplikasi pesan, dengan
tema terang/gelap mengikuti sistem. Android 8.0 (API 26) atau lebih baru.

## Fitur versi pertama

- Pengaturan URL HTTPS VPS dan token akses.
- Token terenkripsi AES-GCM; kunci berada di Android Keystore. Backup app dinonaktifkan.
- Daftar sesi dari VPS, percakapan baru, dan membuka kembali riwayat.
- Jawaban streaming, status tool, tombol stop, dan perintah slash backend.
- Dialog persetujuan tindakan (sekali/selama sesi/tolak) dan pertanyaan klarifikasi.
- Reconnect dengan backoff, replay event, dan fallback ke riwayat tersimpan.
- Koneksi ditutup ketika app masuk background; tidak ada push notification/background service.
- Layout mengikuti lebar jendela yang tersedia (termasuk split-screen dan inset sistem).
  Kolom draf membatasi tinggi secara otomatis agar ruang chat dan tombol kirim tetap tersedia.

Versi ini belum menyertakan lampiran, input suara, atau manajemen provider dari Android.
Atur provider/model/API key langsung di VPS. Tidak ada perubahan backend yang diperlukan.

## Menyiapkan VPS

Gunakan user dan profil C-lite yang biasanya dipakai di VPS. Pastikan provider/model sudah
berfungsi. Buat token khusus Android (jangan kirim token ke chat atau commit ke Git):

```sh
clite-rust serve token create android --days 90
clite-rust serve --host 127.0.0.1 --port 8765
```

Simpan token yang ditampilkan di perangkat Android. Token bernama tetap berlaku ketika
proses backend restart, hingga kedaluwarsa/dicabut. Jalankan server lewat service manager
untuk penggunaan terus-menerus, dengan user, profil, dan environment provider yang sama.

Pasang reverse proxy HTTPS dengan domain dan sertifikat valid. Berikut contoh **Caddyfile**
untuk endpoint Android; ganti domain dengan domain yang DNS-nya menunjuk ke VPS:

```caddyfile
clite.domainlo.com {
    handle /api/* {
        reverse_proxy 127.0.0.1:8765 {
            header_up Host 127.0.0.1:8765
        }
    }
    handle {
        respond "Not found" 404
    }
}
```

Caddy menangani HTTPS dan WebSocket upgrade. Backend hanya mendengarkan loopback.
Header Host internal diperlukan karena C-lite menolak Host publik pada listener loopback.
Jangan menonaktifkan pemeriksaan token, TLS, atau Origin. App native memakai Authorization
Bearer dan tidak mengirim Origin; token tidak berada di URL/log akses proxy.
Contoh ini menyediakan API untuk Android, bukan dashboard browser publik.

Periksa dari luar VPS:

```sh
curl --fail https://clite.domainlo.com/api/health
```

Harus mengembalikan `ok: true`. Di app, masukkan `https://clite.domainlo.com` (tanpa
`/api/ws`, query token, atau fragment), lalu token. Endpoint dengan prefix reverse proxy
seperti `https://example.com/clite` juga didukung jika proxy mempertahankan rute tersebut.

Jika ditolak: cek token belum kedaluwarsa, Host proxy, sertifikat TLS, dan dukungan
WebSocket. Jangan membuka port backend tanpa autentikasi. Token memberi akses ke kemampuan
agent; API key provider cukup disimpan di VPS.

## Build

Prasyarat: JDK 17+ (diuji JDK 21), Android SDK platform 35, build-tools 35.0.0.
Wrapper mematok Gradle 8.11.1 beserta checksum SHA-256. Tidak memerlukan Node/npm.

```sh
cd apps/android
export JAVA_HOME=/path/to/jdk
export ANDROID_HOME=/path/to/android-sdk
./gradlew assembleDebug testDebugUnitTest lintDebug
```

APK: `app/build/outputs/apk/debug/app-debug.apk`. Ini APK debug bertanda tangan untuk
instalasi langsung/pengujian, bukan paket rilis Play Store. Untuk rilis distribusi,
gunakan keystore milik pemilik aplikasi dan signing configuration lokal, jangan commit kunci.

Pada environment cloud task ini, toolchain berada di `/workspace/android-tools`:

```sh
export JAVA_HOME='/workspace/android-tools/jdk-21.0.9+10'
export ANDROID_HOME=/workspace/android-tools/sdk
export GRADLE_USER_HOME=/workspace/android-tools/gradle-home
```

Proxy dan truststore khusus cloud berada di Gradle user home, bukan source proyek.
Gunakan proxy/CA platform dengan TLS verification tetap aktif. Tidak ada kredensial VPS
atau provider di source, APK, atau konfigurasi build.

## Tes

`testDebugUnitTest` menjalankan reducer transcript, kebijakan URL/token, transport WebSocket,
request dua arah, penolakan auth, pending request, lifecycle UI, tema dan render layar.
Tes backend nyata dilewati jika tidak diluncurkan melalui harness berikut:

```sh
# Dari root repo, dengan toolchain Android di environment:
cargo build --release -p clite-cli
python3 apps/android/scripts/smoke_backend.py
```

Harness menyalakan `clite-rust serve` sementara (dari `CLITE_RUST_BIN`, `target/release`,
`target/debug`, atau PATH, dengan `CLITE_RUST_HOME` sementara) dengan provider mock dan token acak, menjalankan
client Java yang sama dengan app untuk chat streaming, history, daftar sesi, dan reconnect,
lalu mematikan backend. Tidak menggunakan data/config/kredensial VPS asli.

Tes UI memakai Robolectric Android API 35 dan renderer native. Preview PNG dengan data
fixture dibuat di `app/build/screenshots/`. Preview tersebut bukan percakapan dari VPS nyata.
Tes layout memeriksa batas elemen pada layar 320×568 dp, 360×640 dp dengan font 1,5×,
landscape 640×360 dp dengan font normal dan 2×, jendela yang diperkecil, serta viewport
setinggi 360 dp yang mensimulasikan ruang tersisa saat keyboard terbuka. Tes juga memakai
inset 24 dp dan draf/pesan panjang. Konten panjang digulir vertikal, tanpa fitur zoom.
Tes perangkat Android fisik dan koneksi ke VPS milik pengguna tetap perlu dilakukan setelah
instalasi; keberhasilan tes lokal tidak mengklaim keduanya sudah diuji.

Debug build hanya mengizinkan HTTP untuk `localhost`, `127.0.0.1`, dan emulator host
`10.0.2.2` agar integrasi lokal bisa diuji. Alamat VPS tetap wajib HTTPS. Release build
menolak seluruh koneksi cleartext dan token tidak diteruskan lewat redirect.
