# Arsitektur

clite-rust adalah satu binary (`clite-rust`, crate `clite-cli`) yang dibangun dari beberapa crate
berlapis. Lapisan bawah tidak tahu apa-apa tentang lapisan di atasnya.

## Peta crate

```
                      clite-cli  (binary clite-rust)
                          |
     +---------+----------+-----------+-----------+-----------------+
     |         |          |           |           |                 |
 clite-tui  clite-server  clite-gateway  clite-cron  clite-mcp-server
     |         |          |
     |      clite-rpc ----+
     |         |
     +----> clite-agent ----------------------------+
               |            |           |           |
        clite-providers  clite-tools  clite-ext  clite-memory
               |            |           |           |
               +------------+-----+-----+-----------+
                                  |
                       clite-state, clite-core
```

| Lapisan | Crate | Peran |
| --- | --- | --- |
| Fondasi | `clite-core` | Tipe pesan, trait `Provider` dan `Tool`, konfigurasi, path home, mode izin, bus hook |
| Penyimpanan | `clite-state` | Sesi di SQLite, `MEMORY.md`/`USER.md`, jurnal sesi |
| Kemampuan | `clite-providers` | Memanggil model (Chat Completions, Anthropic Messages, mock) |
| | `clite-tools` | Tool bawaan dan gerbang persetujuan; `clite-computer` untuk layar |
| | `clite-ext` | MCP client, plugin, shell hook, skill |
| | `clite-memory` | Vault memori jangka panjang dan konsolidasi |
| Inti | `clite-agent` | Loop agent dan `Runtime` sesi yang dipakai semua permukaan |
| Permukaan | `clite-tui` | TUI di proses yang sama dengan agent |
| | `clite-rpc` | JSON-RPC untuk front-end lain (stdio, WebSocket) dan ACP |
| | `clite-server` | HTTP/WebSocket: dashboard, aplikasi, API kompatibel OpenAI |
| | `clite-gateway` | Telegram, Discord, Slack, WhatsApp |
| | `clite-cron` | Tugas terjadwal, goal, loop otonom |
| | `clite-mcp-server` | clite-rust sebagai MCP server |
| | `clite-a2a` | Konektor antar-agen (A2A): klien, server, token per agen; mati secara bawaan |
| Aplikasi | `clite-desktop` | Menjalankan `clite-rust serve` dan membuka dashboard di jendela native |

`clite-desktop`, dashboard `apps/web`, dan aplikasi `apps/android` tidak memuat agent sendiri:
semuanya klien dari `clite-rust serve` lewat protokol JSON-RPC yang sama.

## Alur satu giliran

1. **Masuk.** `clite-cli` membaca argumen, memilih home dan profil (`clite-core`), memuat
   `config.yaml`, lalu membuat `Runtime` dari `clite-agent`. TUI memakainya langsung; `serve`
   membuat satu `Runtime` per sesi lewat `Hub` di `clite-rpc`; gateway lewat runner-nya sendiri.
2. **Pesan pengguna.** `Runtime::run_turn` menyimpan pesan ke `clite-state`, menambahkan memori
   yang relevan (`clite-memory`), dan menyusun prompt sistem (identitas, `SOUL.md`, file konteks
   proyek, skill).
3. **Model.** Bila prompt mendekati batas konteks, riwayat dikompresi. Lalu `clite-providers`
   memanggil model, dengan retry, backoff, dan rute fallback (`fallback_providers`) bila gagal.
4. **Tool.** Panggilan tool dari model melewati gerbang persetujuan di `clite-tools`: diizinkan,
   ditanyakan ke pengguna, atau ditolak, sesuai mode izin. Tool MCP dan plugin datang dari
   `clite-ext`. Hasilnya masuk riwayat dan loop kembali ke langkah 3.
5. **Selesai.** Model menjawab tanpa panggilan tool. Jawaban dan pemakaian token disimpan, event
   dikirim ke permukaan yang menunggu (layar TUI, event JSON-RPC, pesan chat).

Setiap titik tunggu dalam giliran bisa dibatalkan (interupsi), dan setiap panggilan tool di
riwayat selalu punya hasil, apa pun cara giliran berakhir.

## Di atas inti

- `clite-server` membungkus `clite-rpc` dengan HTTP: dashboard tertanam di `/`, JSON-RPC di
  `/api/ws`, dan token akses di setiap rute `/api` kecuali health.
- `clite-gateway` menerjemahkan pesan chat menjadi giliran agent dan persetujuan menjadi tombol.
- `clite-cron` menjalankan tugas yang jatuh tempo lewat `JobRunner` yang disediakan pemanggil,
  sehingga crate cron sendiri tidak bergantung pada agent.
