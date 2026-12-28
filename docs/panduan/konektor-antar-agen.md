# Konektor antar-agen (A2A)

C-lite bisa menitipkan tugas ke agen lain (Hermes, agen buatan sendiri, hub Nexa nanti) dan
menerima tugas dari mereka, lewat protokol terbuka A2A v1.0. Ini fitur pelengkap: **mati secara
bawaan**, dan alur inti C-lite tidak berubah selama `agents.enabled` tidak dinyalakan.

Rancangan dan alasannya: [rancangan-konektor-antar-agen.md](../rancangan/konektor-antar-agen.md).

## Yang perlu Bos isi

Bagian ini tidak bisa ditebak, jadi harus diisi sesuai jaringan Bos:

| Isian | Contoh | Di mana |
| --- | --- | --- |
| Alamat WireGuard host ini | `10.66.0.4` | `agents.listen[].address` |
| Subnet tunnel WireGuard di CHR | `10.66.0.0/24` | `agents.listen[].allow_sources` |
| Alamat tiap agen lain | `http://10.66.0.2:9900` | `agents.peers.<nama>.addresses` |
| Nama node Tailscale tiap agen (opsional) | `hermes-riset` | `agents.peers.<nama>.tailscale_node` |
| Token dari tiap agen | `token-dari-hermes` | `~/.clite-rust/.env`, nama di `token_env` |

Jangan pakai rentang `100.64.0.0/10` untuk WireGuard: itu milik Tailscale.

## Contoh lengkap

`~/.clite-rust/config.yaml`:

```yaml
agents:
  enabled: true
  self:
    id: clite
    name: C-lite
    description: Agen kerja utama Bos (kode, server, MikroTik)
  listen:
    - network: wireguard
      address: 10.66.0.4          # alamat wg0 host ini
      port: 9910
      allow_sources: [10.66.0.0/24]
    - network: tailscale
      address: auto               # dibaca dari `tailscale ip -4`
      port: 9910
  peers:
    hermes-riset:
      description: Riset dan rangkuman web
      addresses: [http://10.66.0.2:9900, http://hermes-riset.tailnet-anda.ts.net:9900]
      expect_source: 10.66.0.2    # token Hermes hanya sah dari alamat ini (di WireGuard)
      tailscale_node: hermes-riset
      policy: penuh
```

`~/.clite-rust/.env`:

```
A2A_TOKEN_HERMES_RISET=token-yang-diberikan-hermes
```

Alamat sebuah agen dicoba berurutan: WireGuard dulu, Tailscale kalau WireGuard tidak menjawab.

## Menyambungkan dengan Hermes

1. Di C-lite, buat token untuk Hermes. Token ditampilkan sekali dan hanya hash-nya yang disimpan:

   ```bash
   clite-rust agents token create hermes-riset
   ```

2. Di Hermes, nyalakan A2A dan daftarkan C-lite (lihat dokumentasi A2A Hermes):
   - Untuk menerima dari C-lite: `gateway.platforms.a2a.enabled: true`, `A2A_HOST` diisi alamat
     WireGuard-nya, dan token yang Hermes buat untuk C-lite dimasukkan ke `A2A_PEER_TOKENS`
     sebagai `clite:<token>`. Token itu juga ditulis di `.env` C-lite sebagai
     `A2A_TOKEN_HERMES_RISET`.
   - Untuk mengirim ke C-lite: toolset `a2a` dinyalakan, dan C-lite didaftarkan di `a2a_agents`
     dengan `url: http://10.66.0.4:9910` dan `auth: {type: bearer, token: <token dari langkah 1>}`.

3. Jalankan listener. Cara yang disarankan adalah lewat gateway, supaya permintaan izin muncul
   sebagai tombol di Telegram:

   ```bash
   clite-rust gateway run          # listener ikut jalan bila agents.listen diisi
   # atau sendiri, izin lewat: clite-rust tasks allow|deny <id>
   clite-rust agents serve
   ```

4. Periksa:

   ```bash
   clite-rust agents doctor --reach
   clite-rust agents ping hermes-riset
   ```

## Perintah

| Perintah | Fungsi |
| --- | --- |
| `clite-rust agents` / `agents peers` | Daftar agen, token keluar dan masuk |
| `agents serve` | Mendengar di alamat `agents.listen` |
| `agents token create\|list\|revoke <agen>` | Token yang dipakai agen lain untuk menjangkau C-lite |
| `agents ping [agen]` | Ambil kartu agen untuk cek terjangkau |
| `agents doctor [--reach]` | Cek config, listener, token, Tailscale, dan (dengan `--reach`) tiap agen |
| `agents card` | Kartu agen C-lite sendiri |
| `agents discover` | Node tailnet yang punya tag agen (`agents.tailscale.tag`) |

## Tool untuk model

Toolset `agents` ada di toolset CLI dan gateway, tapi hanya muncul bila `agents.enabled: true` dan
ada minimal satu agen:

- `a2a_list`: agen yang dikenal, dengan `check: true` sekalian dicek terjangkau.
- `a2a_send`: titipkan tugas (pesan, `files`, `data`), tunggu hasil atau `wait: false`.
- `a2a_task`: status dan hasil tugas yang pernah dikirim, atau daftar yang terbaru.
- `a2a_cancel`: batalkan tugas yang masih jalan.

## Menunggu hasil dan lampiran

- `a2a_send` langsung dapat id tugas dan mencatatnya, baru menunggu hasil. Kalau menunggunya
  terputus, hasilnya masih bisa diambil dengan `a2a_task`.
- Pesan yang mungkin sudah sampai tidak dikirim lagi lewat alamat lain, supaya pekerjaannya tidak
  dobel. C-lite bilang terus terang kalau tidak tahu pesannya sampai atau tidak.
- Menghentikan C-lite selagi menunggu juga membatalkan tugas itu di agen tujuan.
- Lampiran boleh sampai `agents.limits.max_attachment_mb` per pesan (bawaan 10), termasuk yang
  dikirim bersama jawaban atas pertanyaan. Yang masuk disimpan di
  `~/.clite-rust/a2a/inbox/<id tugas>/` dan terhapus bersama tugasnya.
- Subagent terikat tugas yang sama: batas hop dan larangan meneruskan (`may_forward: false`)
  berlaku juga untuknya.

## Izin

Keputusan Bos: agen lain boleh meminta semua tool, dan aksi destruktif tetap minta izin Bos.

- Tugas dari agen lain berjalan sebagai sesi platform `a2a`, dengan pesan pengirim dipagari
  sebagai data tak tepercaya.
- Aksi destruktif ditanyakan ke operator (tombol Telegram lewat gateway, atau
  `clite-rust tasks allow|deny <id>`). Agen pengirim tidak bisa menjawabnya. Tanpa jawaban sampai
  `autonomy.approval_timeout_minutes`, aksinya ditolak.
- `clarify` di tugas masuk tidak ditanyakan ke Bos: tugas berhenti dengan status
  `INPUT_REQUIRED` dan pertanyaannya kembali ke agen pengirim.
- Mode izin tugas masuk dibatasi `max_mode` kebijakan pengirim. `bypass` tidak pernah bisa.
- Kebijakan `tamu` bawaan (web dan skill saja, mode plan) bisa dipasang untuk agen yang belum
  dipercaya.

## Kalau C-lite restart

Tugas masuk disimpan di `~/.clite-rust/a2a/tasks/`, satu file per tugas (500 terakhir), jadi tetap
ada setelah C-lite dihentikan, diperbarui, atau mati mendadak:

- Tugas yang sudah selesai tetap punya hasilnya, dan pertanyaan yang belum dijawab masih bisa
  dijawab.
- Tugas yang sedang dikerjakan dilanjutkan di sesi yang sama, dengan id yang sama. Perintah yang
  sedang jalan ikut berhenti, dan agennya diminta memeriksa dulu sebelum mengulanginya.
- Izin yang masih menunggu ditutup, lalu ditanyakan lagi.
- Batas waktunya (`agents.limits.task_timeout`) tetap dihitung dari awal tugas, termasuk selama
  C-lite mati.
- Tugas yang sudah tiga kali terpotong karena C-lite mati mendadak dinyatakan gagal, supaya tidak
  menjatuhkan C-lite terus-menerus. Restart biasa tidak dihitung.

Pengirim yang sedang menunggu jawaban akan terputus. Hasilnya bisa diambil dengan `GetTask` (di
C-lite: `a2a_task`) memakai id tugas itu.

Satu home hanya punya satu listener: `agents serve` menolak jalan selagi listener gateway aktif, dan
listener gateway menunggu sampai `agents serve` berhenti.

## Lewat Nexa

Bila Nexa sudah ada, cukup ubah satu baris per agen:

```yaml
  peers:
    nexa:
      addresses: [http://10.66.0.10:9920]
    hermes-ops:
      via: nexa       # dikirim ke Nexa, Nexa yang meneruskan
```

Model tetap memanggil `a2a_send` dengan nama `hermes-ops`.

## Batas yang diketahui

- Tugas masuk berjalan di proses listener, belum di proses worker tersendiri seperti `mcp serve`.
- Push notification, kartu bertanda tangan, dan mTLS belum ada (lihat [ROADMAP](../../ROADMAP.md)).
