# Rancangan: konektor antar-agen

Status: **dibangun** sebagai fitur pelengkap, mati secara bawaan (`agents.enabled: false`).
Panduan pemakaian: [konektor-antar-agen.md](../panduan/konektor-antar-agen.md). Dokumen ini menjawab satu pertanyaan: bagaimana C-lite
bicara dengan agen lain (Hermes, agen buatan sendiri, hub Nexa nanti) di atas WireGuard maupun
Tailscale, sehingga jalur langsung dan jalur lewat Nexa sama-sama jalan tanpa ubahan di C-lite.

## Status pembangunan

| Fase | Isi | Status |
| --- | --- | --- |
| 1 | Crate `clite-a2a`: tipe A2A, config `agents`, jejak hop, token per agen, klien dengan alamat cadangan, server JSON-RPC + SSE | Selesai |
| 2 | Tool `a2a_list`, `a2a_send`, `a2a_task`, `a2a_cancel` (toolset `agents`; nama `agent_task` sudah dipakai antrean otonom) | Selesai |
| 3 | Runner tugas masuk (sesi agent, izin lewat operator), `clite-rust agents ...`, server di gateway | Selesai |
| 4 | Jaringan: WhoIs dan penemuan Tailscale, alamat `auto`, `agents doctor` | Selesai |

Yang berbeda dari rancangan awal:

- Tool bernama `a2a_list`, `a2a_send`, `a2a_task`, `a2a_cancel`, karena `agent_task` sudah dipakai
  antrean otonom (dan Hermes juga memakai awalan `a2a_`).
- Tipe A2A ditulis sendiri untuk bagian yang dipakai, tanpa dependensi SDK baru.
- Tugas masuk berjalan di proses listener; pemisahan ke proses worker ada di ROADMAP.
- Tugas masuk dan keluar disimpan sebagai file JSON di `<home>/a2a/`, bukan di SQLite.

## Ringkasan keputusan

1. **Protokol: A2A v1.0** (binding JSON-RPC 2.0 di atas HTTP, streaming lewat SSE). Hermes sudah
   bicara A2A v1.0 di dua arah, jadi C-lite bisa langsung bicara dengan Hermes tanpa adaptor.
2. **Jaringan tidak dikenal protokol.** WireGuard dan Tailscale hanya memberi alamat IP yang bisa
   dijangkau. Konektor cukup tahu: di alamat mana ia mendengar, dari sumber mana ia menerima,
   dan ke alamat mana ia mengirim. Satu agen boleh punya beberapa alamat (WireGuard dulu, lalu
   Tailscale) yang dicoba berurutan.
3. **Identitas tidak bergantung pada jaringan.** Setiap agen punya token sendiri di dua arah.
   Jaringan hanya lapisan pertama. Di Tailscale bisa ditambah cek WhoIs, di WireGuard cek alamat
   sumber yang diharapkan.
4. **Nexa hanyalah satu agen A2A lagi.** Kirim langsung ke Hermes atau kirim ke Nexa supaya
   diteruskan ke Hermes memakai kode yang sama. Bedanya hanya satu baris di config.
5. **Izin tetap milik C-lite.** Permintaan dari agen lain diperlakukan sebagai data tak
   tepercaya. Aksi berisiko tetap lewat gerbang izin C-lite dan ditanyakan ke operator (TUI,
   Telegram, CLI). Agen lain tidak pernah bisa menyetujuinya.

## Yang sudah ada di C-lite

| Bagian | Isi | Cocok untuk antar-agen? |
| --- | --- | --- |
| `clite-mcp-server` | `clite-rust mcp serve`: tool `clite_chat` dan skill, stdio atau HTTP dengan bearer token, tiap chat di proses worker, persetujuan selalu ditolak (`DenyAll`) | Sebagian. Agen lain bisa memanggil C-lite sebagai tool, tapi satu panggilan satu giliran yang ditunggu sampai selesai. Tidak ada tugas panjang, progres, atau arah sebaliknya |
| `clite-rpc` ACP | Editor (Zed dan lain-lain) menyetir agent lewat stdio | Tidak. ACP adalah editor ke agen, satu mesin |
| `clite-agent` delegasi | `delegate_task`: anak agent di proses yang sama | Pola yang mirip (ringkasan masuk, laporan keluar), tapi lokal |
| `clite-server` | Token bernama yang disimpan sebagai hash (`tokens.json`), webhook bertanda HMAC, payload dipagari sebagai data tak tepercaya | Ya. Token, HMAC, dan pemagaran dipakai ulang |
| `clite-cron` operator | Aksi berisiko dari giliran tanpa pengawas menunggu ya/tidak dari operator (tombol Telegram, `ya <id>`, `clite-rust tasks allow`). Giliran itu sendiri tidak pernah bisa menjawab | Ya. Inilah jalur persetujuan untuk tugas dari agen lain |
| Gerbang izin | `approvals.ask: destructive`, mode izin, path terlindungi, penolakan hardline | Ya, tanpa ubahan |

Jalan pintas yang sudah bisa dipakai hari ini: Hermes punya MCP client, jadi Hermes bisa
memanggil `clite_chat` lewat `clite-rust mcp serve --transport http` di alamat WireGuard. Itu
cukup untuk tanya-jawab pendek. Konektor di dokumen ini untuk yang belum bisa: C-lite menitipkan
tugas ke agen lain, tugas panjang dengan progres, dan pembatalan.

## Kenapa A2A

| Pilihan | Untuk apa dibuat | Catatan |
| --- | --- | --- |
| **A2A v1.0** | Agen dengan agen | Ada kartu agen, tugas dengan status, streaming, batal, lampiran, ekstensi. Standar terbuka (Linux Foundation). Hermes mendukungnya di dua arah |
| MCP | Agen dengan tool | Model memanggil fungsi. Tidak punya konsep tugas antar-agen yang berjalan lama |
| ACP | Editor dengan agen | stdio, satu mesin |
| API kompatibel OpenAI | Klien dengan model | Hermes punya (`/v1/runs`), tapi tiap agen beda bentuknya |

Dengan A2A, C-lite tidak terkunci ke Hermes. Agen apa pun yang bicara A2A bisa diajak, dan Nexa
cukup bicara A2A juga.

Yang dipakai dari spesifikasi v1.0:

- **Kartu agen** di `GET /.well-known/agent-card.json`: nama, deskripsi, skill, alamat, skema
  keamanan.
- **Metode:** `SendMessage`, `SendStreamingMessage` (SSE), `GetTask`, `CancelTask`,
  `SubscribeToTask` (sambung ulang stream). Nanti: `ListTasks`, konfigurasi push notification.
- **Status tugas:** `SUBMITTED`, `WORKING`, `INPUT_REQUIRED`, `AUTH_REQUIRED`, lalu yang final:
  `COMPLETED`, `FAILED`, `CANCELED`, `REJECTED`.
- **Part:** satu bentuk dengan isi `text`, `raw` (base64), `url`, atau `data` (JSON), plus
  `mediaType` dan `filename`.
- **`contextId`** mengikat beberapa tugas jadi satu percakapan.
- **Ekstensi** lewat header `A2A-Extensions` dan `metadata`, untuk hal yang belum ada di standar
  (hitungan hop, lihat di bawah).

## Bentuk di kode

Satu crate baru, `clite-a2a`, di lapisan permukaan, sejajar dengan `clite-mcp-server`:

```
clite-a2a
  card      kartu agen C-lite dan pembaca kartu agen lain
  client    keluar: kirim tugas, ikuti stream, cek status, batalkan
  server    masuk: endpoint JSON-RPC + SSE di axum
  peers     daftar agen dari config, token, alamat, kebijakan
  net       listener per jaringan, filter alamat sumber, penemuan Tailscale, WhoIs
  trace     ekstensi hop dan jejak
  store     tugas masuk dan keluar di SQLite (clite-state), supaya tahan restart
```

Sisi keluar menjadi tool bagi model (toolset `agents`):

| Tool | Fungsi |
| --- | --- |
| `agent_list` | Agen yang dikenal, skill di kartunya, dan apakah sedang terjangkau |
| `agent_send` | Kirim tugas (ringkasan + lampiran) ke satu agen. Bisa menunggu hasil, atau langsung kembali dengan id tugas |
| `agent_task` | Status dan hasil sebuah tugas yang pernah dikirim |
| `agent_cancel` | Batalkan tugas yang masih jalan |

Hasil tugas async yang datang belakangan masuk sebagai event, sama seperti inisiatif berbasis
event yang sudah ada, jadi C-lite bisa melanjutkan tanpa menunggu.

Sisi masuk: tiap tugas dari agen lain menjadi satu sesi `Runtime` di platform `a2a`, dijalankan
di proses worker seperti `mcp serve`, sehingga tugas yang macet atau crash hanya mematikan
worker-nya. Listener berjalan di `clite-rust serve` sebagai port terpisah (bukan di port
dashboard), atau sendiri dengan `clite-rust agents serve`.

## Lapisan jaringan

### Prinsip

Konektor tidak memanggil API WireGuard atau Tailscale untuk mengirim data. Keduanya cukup
membuat alamat agen lain bisa dijangkau. Yang diatur konektor:

1. **Di mana mendengar.** Listener selalu terikat ke alamat antarmuka tunnel, tidak ke
   `0.0.0.0`. Boleh lebih dari satu: satu di `wg0`, satu di `tailscale0`.
2. **Dari mana menerima.** Setiap listener punya daftar sumber yang diizinkan (CIDR). Koneksi
   dari luar daftar ditutup sebelum dibaca.
3. **Ke mana mengirim.** Setiap agen punya satu atau beberapa alamat, dicoba berurutan.

### WireGuard (lewat MikroTik CHR)

- **Alamat:** dari config. WireGuard tidak punya penemuan otomatis.
- **Ikat ke:** alamat `wg0` di host itu, misalnya `10.66.0.4`. Bila antarmuka belum ada saat
  start, listener mencoba lagi berkala dan mencatatnya, bukan pindah ke alamat lain.
- **Sumber diizinkan:** subnet tunnel, misalnya `10.66.0.0/24`.
- **Cek tambahan:** `expect_source` per agen. Di WireGuard, alamat sumber terikat ke kunci peer
  lewat `allowed-address`, jadi token agen A yang datang dari IP agen B ditolak.
- **Catatan CHR (hub-and-spoke):** supaya host satu bisa menjangkau host lain lewat CHR:
  - Di CHR, tiap host jadi satu peer dengan `allowed-address` alamat /32-nya, tanpa tumpang tindih.
  - Chain forward di CHR mengizinkan lalu lintas masuk dan keluar `wg0`.
  - Di tiap host, peer CHR memakai `allowed-address` seluruh subnet tunnel, dengan keepalive
    sekitar 25 detik.
  - Kalau CHR mati, jalur WireGuard putus, dan di situ alamat Tailscale berguna sebagai cadangan.
- **Subnet:** jangan pakai rentang `100.64.0.0/10` untuk WireGuard, karena itu milik Tailscale dan
  akan bentrok bila satu host menjalankan keduanya.

### Tailscale

- **Alamat:** dari config, atau ditemukan otomatis (opsional). C-lite membaca daftar peer dari
  LocalAPI `tailscaled`, sama dengan `tailscale status --json`. Yang diambil: peer yang `Online`
  dan punya tag tertentu (misalnya `tag:agent`). Lalu C-lite membaca kartu agennya di
  `http://<nama-MagicDNS>:<port>/.well-known/agent-card.json`. Peer hasil penemuan hanya
  **diusulkan**: belum bisa dipakai sebelum diberi token dan kebijakan
  (`clite-rust agents peers add`).
- **Ikat ke:** alamat Tailscale host (`100.x.y.z`), atau `auto` (dibaca dari LocalAPI).
- **Sumber diizinkan:** `100.64.0.0/10` dan `fd7a:115c:a1e0::/48`.
- **Cek tambahan:** WhoIs di LocalAPI dengan alamat sumber koneksi. Hasilnya nama node dan tag,
  yang harus cocok dengan `tailscale_node` agen itu. Header identitas dari `tailscale serve` kosong
  untuk node bertag, jadi WhoIs-lah yang dipakai.
- **ACL tailnet (grants):** hanya node `tag:agent` ke `tag:agent` di port A2A, misalnya:

  ```json
  {"src": ["tag:agent"], "dst": ["tag:agent"], "ip": ["tcp:9900", "tcp:9910"]}
  ```
- **MikroTik:** Tailscale tidak ada sebagai paket native RouterOS. Yang ada hanya container
  komunitas yang ditandai untuk riset. Jadi CHR tetap jalur WireGuard, dan Tailscale dipasang di
  host agen.

### TLS

Lalu lintas di dalam WireGuard dan Tailscale sudah terenkripsi ujung ke ujung antar-host. Jadi
**HTTP biasa di dalam tunnel dengan bearer token** adalah bawaan yang wajar dan sama dengan cara
Hermes. Pilihan yang tersedia per listener:

- `tls: none`, bawaan, hanya boleh bila listener terikat ke alamat tunnel.
- `tls: tailscale-serve`: `tailscale serve` memasang sertifikat MagicDNS dan meneruskan ke port
  lokal. Ingat, nama mesin akan muncul di log Certificate Transparency publik.
- `tls: file`: sertifikat sendiri lewat rustls, untuk mTLS di fase akhir.

### Di luar tunnel

- Listener **tidak pernah** jatuh ke alamat publik. Kalau alamat tunnel hilang, listener berhenti
  menerima sampai alamat itu kembali.
- Pengiriman keluar yang gagal karena tunnel putus masuk antrean keluar di SQLite dengan backoff,
  lalu dicoba lewat alamat berikutnya bila agen punya lebih dari satu. Tidak ada jalur fallback ke
  internet terbuka.
- `clite-rust agents serve` menolak start dengan `bind` publik kecuali `allow_public: true`
  ditulis eksplisit, dan itu mewajibkan TLS.

## Identitas dan autentikasi

Tiga lapis, semuanya harus lolos:

1. **Jaringan:** listener tunnel dan daftar sumber.
2. **Token per agen, dua arah.**
   - Masuk: `clite-rust agents token create hermes-riset` membuat token yang ditampilkan sekali
     dan disimpan sebagai hash, memakai ulang `clite-server::tokens`.
   - Keluar: token yang diberikan agen lain ditulis di `.env` dan dirujuk lewat `token_env`.
   - Dari token, C-lite tahu siapa pengirimnya, dan dari situ kebijakan mana yang berlaku.
   - Bentuknya sama dengan `A2A_PEER_TOKENS` (`nama:token`) di Hermes.
3. **Pengikat jaringan (opsional, disarankan):** `expect_source` di WireGuard, `tailscale_node`
   atau tag di Tailscale.

Kartu agen C-lite mengumumkan skema `bearer`. Penandatanganan kartu (A2A mendukungnya, Hermes juga
lewat `A2A_TRUSTED_SIGNERS`) dan mTLS masuk fase akhir.

## Siklus tugas

### Mengirim (C-lite ke agen lain)

1. Model memanggil `agent_send` dengan `agent`, `ringkasan`, lampiran, dan `tunggu` (ya/tidak).
2. Konektor menyusun pesan A2A:
   - part `text`: ringkasan tugas dan apa yang diminta kembali
   - part `data`: konteks terstruktur bila ada
   - part file untuk lampiran
   - `metadata`: jejak (lihat Kontrol hop)
3. Isi keluar lewat redaksi kredensial yang sama dengan gerbang tool, jadi token dan kunci tidak
   ikut terkirim.
4. Bila kartu agen mendukung streaming, pakai `SendStreamingMessage`. Progres masuk sebagai
   event dan tampil di TUI atau Telegram. Kalau stream putus, sambung lagi dengan
   `SubscribeToTask`. Kalau tidak bisa, polling `GetTask`.
5. Hasil akhir (artifact) kembali ke model. Bila `tunggu: tidak`, hasilnya datang belakangan
   sebagai event.
6. `messageId` dipakai sebagai kunci idempoten, sehingga kirim ulang setelah koneksi putus tidak
   membuat tugas ganda.

### Menerima (agen lain ke C-lite)

1. Token dicek, lalu kebijakan agen itu dimuat, lalu batas dicek: hop, rate, tugas bersamaan,
   dan anggaran.
2. Tugas dibuat dengan status `SUBMITTED`, lalu `WORKING` setelah worker start.
3. Isi pesan masuk ke prompt **dipagari sebagai data tak tepercaya**, seperti payload webhook.
   Prompt menyebut agen asalnya.
4. Progres giliran (tool yang dipanggil, teks sementara) dikirim sebagai update stream.
5. Bila C-lite butuh klarifikasi dari pengirim, tugas jadi `INPUT_REQUIRED` dengan pertanyaannya.
   Pengirim menjawab dengan pesan baru di `taskId` yang sama.
6. Bila aksi berisiko menunggu operator, status tetap `WORKING` dengan pesan "menunggu persetujuan
   operator C-lite". Pengirim tidak bisa menjawab ini.
7. Selesai: `COMPLETED` dengan artifact, atau `FAILED`, atau `REJECTED` (kebijakan, hop, atau
   batas), atau `CANCELED`.

`CancelTask` memicu interupsi `Runtime` yang sudah ada. Worker diberi waktu tenggang, lalu proses
dan turunannya dihentikan, sama dengan `mcp serve`.

### Lampiran

- `raw` (base64) sampai `max_attachment_mb` (usulan 10 MB). Lebih dari itu ditolak.
- `url` hanya diambil bila host-nya ada di daftar sumber yang diizinkan (alamat tunnel). C-lite
  tidak mengambil URL internet atas perintah agen lain.
- File masuk disimpan di folder kerja tugas, bukan di folder proyek pengguna.

## Kontrol hop dan anti-looping

A2A belum punya hitungan hop, jadi C-lite memakai ekstensi kecil (URI misalnya
`https://github.com/ni-zham/clite/ext/trace/v1`) di `metadata` pesan:

```json
{ "trace_id": "01J...", "hop": 2, "max_hops": 4, "path": ["clite", "nexa", "hermes-riset"],
  "deadline": "2026-12-20T10:00:00Z" }
```

Aturannya:

- **Penerima:**
  - Menolak (`REJECTED`) bila `hop >= max_hops`, bila id-nya sudah ada di `path` (siklus), atau
    bila `deadline` lewat.
  - Saat meneruskan, `hop` naik satu dan id-nya ditambahkan ke `path`.
  - `max_hops` tidak boleh dinaikkan di tengah jalan. Nilai terkecil yang dipakai.
- **Agen yang tidak paham ekstensi** (misalnya Hermes hari ini): C-lite tetap menghitung di
  sisinya, yaitu jumlah pesan bolak-balik per `contextId` dan rate per agen. Hermes sendiri punya
  `A2A_MAX_PINGPONG_TURNS` (bawaan 5).
- **Tugas masuk** tidak boleh memakai `agent_send` lagi kecuali kebijakan agen pengirim
  mengizinkan, dan sisa hop masih ada.

## Langsung atau lewat Nexa

Di mata konektor, Nexa adalah agen A2A biasa dengan token dan kebijakan sendiri. Yang berbeda
hanya cara mengalamatkan:

```yaml
peers:
  hermes-riset:                 # langsung
    addresses: [http://10.66.0.2:9900]
  hermes-ops:                   # lewat Nexa
    via: nexa
  nexa:
    addresses: [http://10.66.0.10:9920, http://nexa.tailnet-anda.ts.net:9920]
```

Untuk `via: nexa`, C-lite mengirim ke Nexa dengan `metadata.route.target = "hermes-ops"`, dan Nexa
meneruskan. Bila `target` kosong, Nexa yang memilih agen (mode otomatis Nexa). Ekstensi jejak
tetap berjalan, dan Nexa menambah hop seperti agen lain. Hasil dan progres kembali lewat tugas
yang sama.

Pindah dari langsung ke lewat Nexa, atau sebaliknya, cukup mengubah satu baris. Model tetap
memanggil `agent_send` dengan nama agen yang sama.

Ke arah masuk, Nexa adalah satu pengirim dengan token sendiri. Nexa juga bisa jadi **saluran
persetujuan** bagi operator C-lite (lihat di bawah), tanpa C-lite mempercayai klaim persetujuan
di dalam pesan.

## Izin dan persetujuan

Urutan cek untuk tugas dari agen lain:

1. **Hardline global** C-lite: tetap ditolak, apa pun kebijakannya.
2. **Kebijakan agen pengirim** (`policies.<nama>`):
   - toolset yang boleh dipakai
   - mode izin tertinggi (`normal`, `accept-edits`, `plan`, atau `auto`; `bypass` tidak pernah
     bisa)
   - batas tugas bersamaan, rate, dan anggaran token
   - boleh atau tidaknya meneruskan ke agen lain
3. **Gerbang izin biasa** (`approvals.ask: destructive`, path terlindungi).
4. **Yang perlu ditanyakan dikirim ke operator C-lite** lewat `OperatorBroker` yang sudah ada:
   tombol Telegram, `ya <id>`, TUI, `clite-rust tasks allow`. Agen pengirim tidak pernah bisa
   menjawabnya. Kalau tidak ada jawaban sampai batas waktu, aksinya ditolak, dan agen di dalam
   tugas lanjut dengan penolakan itu.

**Keputusan Bos (2026-12-19): agen lain boleh meminta semua tool, dan aksi destruktif tetap
minta izin Bos.** Jadi kebijakan bawaan untuk agen yang dikenal adalah `penuh`:

- semua toolset terbuka, termasuk memori, cron, dan `agent_send` (meneruskan ke agen lain, tetap
  dibatasi hop);
- mode izin tertinggi `normal` dengan `approvals.ask: destructive`, jadi hanya aksi yang bisa
  merusak sesuatu yang ditanyakan, dan selalu ke Bos lewat operator;
- `clarify` dari tugas masuk tidak ditanyakan ke Bos, melainkan dikembalikan ke agen pengirim
  sebagai `INPUT_REQUIRED`.

Catatan implementasi: sesi platform `a2a` memakai approver operator, sehingga gerbang
memperlakukannya seperti sesi yang diawasi. Tanpa itu, gerbang menganggap sesi tanpa pengawas dan
akan menanyakan semua aksi berisiko, bukan hanya yang destruktif.

Kebijakan yang lebih sempit tetap bisa dipasang per agen, misalnya untuk agen baru yang belum
dipercaya.

Arah sebaliknya: saat C-lite menitipkan tugas ke Hermes, aturan izin Hermes yang berlaku di sisi
Hermes. Bila Hermes membalas `INPUT_REQUIRED`, model C-lite boleh menjawab pertanyaan klarifikasi.
Tapi pertanyaan yang meminta persetujuan aksi berisiko diteruskan ke operator, bukan dijawab
sendiri oleh model.

Lewat Nexa: persetujuan dari Nexa tidak otomatis berlaku di C-lite. Kalau Bos ingin semua
persetujuan diputuskan di Nexa, Nexa didaftarkan sebagai salah satu saluran operator. Persetujuan
tetap diminta dan dicatat oleh C-lite, hanya tombolnya muncul di Nexa.

## Contoh config

`~/.clite-rust/config.yaml` di host C-lite:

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
      address: auto               # dibaca dari tailscaled
      port: 9910
      allow_sources: [100.64.0.0/10, fd7a:115c:a1e0::/48]
  tailscale:
    discovery: true
    tag: tag:agent
    whois: true
  limits:
    max_hops: 4
    max_concurrent: 2
    rate_per_minute: 30
    task_timeout: 1800            # detik
    max_attachment_mb: 10
  peers:
    hermes-riset:
      addresses: [http://10.66.0.2:9900, http://hermes-riset.tailnet-anda.ts.net:9900]
      token_env: A2A_TOKEN_HERMES_RISET    # token yang diberikan Hermes untuk C-lite
      expect_source: 10.66.0.2
      tailscale_node: hermes-riset
      policy: penuh
  policies:
    penuh:                        # keputusan Bos: semua tool, destruktif tetap izin
      toolsets: all
      max_mode: normal            # dengan approvals.ask: destructive
      may_forward: true           # tetap dibatasi max_hops
    tamu:                         # contoh kebijakan sempit untuk agen yang belum dipercaya
      toolsets: [web, file_read, skills]
      max_mode: plan
      may_forward: false
```

`~/.clite-rust/.env`:

```
A2A_TOKEN_HERMES_RISET=token-dari-hermes
```

Token masuk untuk Hermes dibuat dengan `clite-rust agents token create hermes-riset` lalu
diberikan ke Hermes.

Di sisi Hermes, A2A sudah ada:

- **Menerima dari C-lite:** aktifkan `gateway.platforms.a2a`. Isi `A2A_PEER_TOKENS` dengan
  `clite:<token>` dan `A2A_HOST` dengan alamat wg0-nya, karena tanpa token Hermes hanya menerima
  dari localhost.
- **Mengirim ke C-lite:** nyalakan toolset `a2a` (`hermes tools enable a2a`) dan daftarkan C-lite
  di `a2a_agents` dengan `url` dan `auth: {type: bearer, token}`.

## Rencana build

Setiap fase di branch sendiri, lengkap dengan tes. Bos yang membuka dan me-merge PR.

| Fase | Isi | Selesai bila |
| --- | --- | --- |
| 0. Uji coba | Pilih antara crate `a2a-lf` (SDK Rust di org a2aproject, axum) atau tipe sendiri untuk subset yang dipakai. Uji kirim-terima dengan Hermes A2A di satu mesin | C-lite dan Hermes bertukar satu tugas di localhost |
| 1. Keluar | `clite-a2a` client, daftar agen dari config, token keluar, tool `agent_list`/`agent_send`/`agent_task`/`agent_cancel`, streaming, polling, antrean keluar di SQLite | C-lite menitipkan tugas ke Hermes lewat WireGuard dan menerima hasilnya |
| 2. Masuk | Kartu agen, `SendMessage`, `SendStreamingMessage`, `GetTask`, `CancelTask`, `SubscribeToTask`, worker per tugas, token masuk (hash), kebijakan per agen, persetujuan lewat operator, ekstensi jejak, batas | Hermes menitipkan tugas ke C-lite, dan aksi destruktif muncul sebagai tombol di Telegram |
| 3. Jaringan | Banyak listener, filter sumber, `expect_source`, penemuan dan WhoIs Tailscale, alamat cadangan, perilaku saat tunnel putus, `clite-rust agents peers/ping/doctor` | Cabut WireGuard, tugas pindah ke Tailscale tanpa campur tangan |
| 4. Lanjutan | Push notification, `ListTasks`, kartu bertanda tangan, mTLS, pane tugas antar-agen di TUI, `via: nexa` begitu Nexa ada | Sesuai kebutuhan |

Fase 0 sampai 2 sudah cukup untuk C-lite dan Hermes saling bicara lewat WireGuard. Tailscale dan
cadangan alamat ada di fase 3.

## Keputusan atas pertanyaan terbuka

Bos meminta semuanya diputuskan sesuai rekomendasi (2026-12-19), dengan konektor sebagai pelengkap:

1. **Peta host dan subnet:** tidak ditanam di kode; diisi di `agents.listen` dan `agents.peers`.
   Daftar isiannya ada di [konektor-antar-agen.md](../panduan/konektor-antar-agen.md).
2. **Port:** C-lite `9910`, Hermes `9900` (bawaannya), Nexa `9920`.
3. **Kebijakan tugas masuk:** semua tool, aksi destruktif tetap minta izin Bos (`penuh`).
4. **Pertanyaan balik dari agen lain:** model C-lite boleh menjawab klarifikasi; persetujuan aksi
   berisiko tidak pernah dijawab model, selalu ke Bos.
5. **Nexa:** agen A2A biasa yang meneruskan tugas (`via: nexa`), dan nanti jadi salah satu
   saluran persetujuan.

## Sumber

- Spesifikasi A2A v1.0: <https://a2a-protocol.org/latest/specification/>
- Perubahan di A2A v1.0: <https://github.com/a2aproject/A2A/blob/main/docs/whats-new-v1.md>
- SDK Rust A2A: <https://github.com/a2aproject/a2a-rs>
- Hermes, A2A: <https://hermesagent.com/docs/user-guide/messaging/a2a>
- Hermes, MCP: <https://hermesagent.com/docs/user-guide/features/mcp>
- Hermes, ACP: <https://hermesagent.com/docs/user-guide/features/acp>
- Hermes, API server: <https://hermesagent.com/docs/user-guide/features/api-server>
- Tailscale CLI (`status`, `whois`): <https://tailscale.com/kb/1080/cli>
- Tailscale grants: <https://tailscale.com/docs/reference/syntax/grants>
- Tailscale serve: <https://tailscale.com/docs/features/tailscale-serve>
- Tailscale bersama VPN lain: <https://tailscale.com/docs/reference/faq/other-vpns>
- MikroTik WireGuard: <https://manual.mikrotik.com/docs/virtual-private-networks/wireguard/>
- MikroTik container: <https://manual.mikrotik.com/docs/containers/>
