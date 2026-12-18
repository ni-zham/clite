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

- Build Windows dan macOS kini datang dari workflow Release (`.github/workflows/release.yml`) sebagai
  artifact. Yang tersisa: menerbitkan rilis GitHub dari artifact itu dan menandatangani binary
  (Windows, macOS).
