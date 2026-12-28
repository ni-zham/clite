# Changelog

Semua perubahan penting dicatat di sini. Formatnya mengikuti
[Keep a Changelog](https://keepachangelog.com/id-ID/1.1.0/), dan versinya mengikuti
[Semantic Versioning](https://semver.org/lang/id/).

## [Unreleased]

### Ditambahkan

- Referensi CLI lengkap di `docs/referensi/cli.md`, dibuat otomatis dari `--help`
  (`scripts/gen-cli-reference.sh`), dan tes yang gagal bila referensi itu atau README tertinggal
  dari perintah yang didaftarkan kode.
- `CONTRIBUTING.md`, `SECURITY.md`, `CHANGELOG.md`, template issue dan pull request, dan
  `CODEOWNERS`.
- Indeks dokumentasi di `docs/README.md`.

### Diubah

- README ditulis ulang: ikhtisar, fitur, instalasi, konfigurasi, mode izin, dan referensi setiap
  perintah CLI, slash command, perintah gateway, dan pintasan keyboard TUI.
- Dokumentasi dikelompokkan: `docs/panduan/`, `docs/referensi/`, `docs/rancangan/`.

## [0.1.0] - belum diberi tag

Versi awal clite-rust di `main`: port Rust lengkap dari C-lite.

- Binary tunggal `clite-rust`: TUI, `chat -q`, server HTTP/WebSocket dengan dashboard tertanam,
  ACP untuk editor, aplikasi desktop dan Android.
- Provider kompatibel OpenAI dan Anthropic, login OAuth, rute fallback, provider `mock`.
- Tool bawaan dengan gerbang persetujuan dan mode izin `normal`, `accept-edits`, `plan`, `auto`,
  serta bypass lewat flag start.
- Sesi SQLite dengan FTS5, jurnal pemulihan, checkpoint file.
- Memori jangka panjang: vault, graf relasi, recall hibrida, konsolidasi.
- Gateway Telegram, Discord, Slack, WhatsApp.
- Cron, goal, loop tugas otonom, inisiatif berbasis kejadian dan model kebiasaan user.
- MCP client dan server, plugin, shell hook, skills hub.
- Konektor antar-agen A2A (mati secara bawaan).
- Eval, benchmark memori offline, dan `evolve`.

[Unreleased]: https://github.com/ni-zham/clite/commits/main
[0.1.0]: https://github.com/ni-zham/clite/commits/main
