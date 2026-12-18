# Roadmap

Pekerjaan yang diketahui masih terbuka.

## MCP server (`clite-rust mcp serve`)

- Proses worker terpisah untuk setiap sesi `mcp serve`.
- Penyaringan skill menurut `requires_*` dan `fallback_for_*` di katalog skill MCP server.
- Mencatat alasan sesi berakhir di database.

## Uji di perangkat nyata

- Aplikasi Android, di perangkat fisik dan emulator.
- Tool `computer` dan aplikasi desktop di Wayland.
- Windows.
- macOS.

## Rilis

- Build rilis Windows dan macOS dari `scripts/package.sh` (sejauh ini hanya Linux yang dibangun).
