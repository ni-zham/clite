# Konektor ARTEX

ARTEX adalah platform eksekutor terpisah yang punya MCP server sendiri (`artex-mcp-server`,
transport stdio). clite-rust sudah punya MCP client penuh, jadi menyambungkan ARTEX tidak perlu
kode inti baru: cukup daftarkan `artex-mcp-server` sebagai MCP server di config. Semua tool ARTEX
datang dari servernya; clite-rust hanya meneruskan panggilan.

## Prasyarat

- ARTEX berjalan (lihat dokumentasi ARTEX sendiri).
- Binary `artex-mcp-server` tersedia di `PATH` mesin yang menjalankan clite-rust.
- Alamat ARTEX (`ARTEX_URL`) dan token, dijangkau lewat tailnet/VPN.

## Daftarkan

Lewat CLI:

```bash
clite-rust mcp add artex \
  --command artex-mcp-server \
  --env ARTEX_URL=https://artex.<tailnet-anda>.ts.net \
  --env 'ARTEX_TOKEN=${ARTEX_TOKEN}'
```

Atau tulis langsung di `~/.clite-rust/config.yaml`:

```yaml
mcp_servers:
  artex:
    command: artex-mcp-server
    env:
      ARTEX_URL: https://artex.<tailnet-anda>.ts.net
      ARTEX_TOKEN: ${ARTEX_TOKEN}
    timeout: 60
```

Simpan tokennya di `~/.clite-rust/.env`:

```
ARTEX_TOKEN=token-asli-anda
```

`${ARTEX_TOKEN}` dibaca dari `.env` saat server dijalankan, jadi token tidak pernah ditulis di
`config.yaml` maupun di argumen shell (yang bisa tersimpan di history). Nilai yang terbaca
diredaksi dari apa yang dibaca model. Variabel `.env` yang tidak ada menjadi error yang menyebut
nama variabelnya, bukan sambungan yang diam-diam gagal.

## Jaringan dan token

- Jangan taruh ARTEX di internet telanjang. Lewatkan `ARTEX_URL` dan token lewat tailnet atau VPN
  (misalnya alamat `.ts.net`).
- Token di `.env` (mode 0600), bukan di `config.yaml` dan bukan di argumen perintah.
- `artex-mcp-server` dijalankan lokal per clite; satu ARTEX bisa melayani beberapa clite.

## Tool yang muncul

Tool sebuah MCP server dinamai `mcp_<nama-server>_<tool>`. Dengan nama server `artex`, tool yang
diumumkan `artex-mcp-server` muncul sebagai, misalnya:

- `mcp_artex_artex_health`
- `mcp_artex_artex_list_tasks`
- `mcp_artex_artex_get_task`
- `mcp_artex_artex_create_task`
- `mcp_artex_retest`

Daftar persisnya mengikuti apa yang diumumkan `artex-mcp-server`; jalankan `mcp test` (di bawah)
untuk melihat yang sebenarnya.

## Verifikasi

- `clite-rust mcp test artex` — connect sekali dan cetak tool yang ditemukan.
- `clite-rust mcp list` — status server yang terkonfigurasi.
- Dalam sesi, minta agent memanggil `mcp_artex_artex_health` untuk memastikan sambungan ke ARTEX
  hidup.

Kalau token salah atau belum ada, server tidak akan start dan pesannya menyebut variabel `.env`
yang kurang.

## Catatan

- Nama tool berawalan `mcp_artex_` (skema standar MCP client). Nama rapi tanpa prefiks berada di
  luar lingkup konektor ini; kalau nanti diinginkan, itu pekerjaan tersendiri (tool Rust tipis),
  bukan bagian dari plumbing konektor.
- Kebijakan ARTEX (scope/deny, budget, approval, governor) ada di ARTEX sendiri, bukan di konektor
  ini. Konektor hanya meneruskan panggilan MCP; ia tidak memutuskan apa pun.
- Gunakan hanya untuk sistem yang Anda miliki atau yang Anda punya izin sah untuk mengujinya.
