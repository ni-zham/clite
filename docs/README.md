# Dokumentasi C-lite

Mulai dari [README](../README.md) untuk instalasi, mulai cepat, dan daftar perintah.

## Panduan

Langkah demi langkah untuk satu tujuan.

| Dokumen | Isi |
| --- | --- |
| [Konektor ARTEX](panduan/konektor-artex.md) | Contoh menyambungkan sebuah MCP server, dari daftar sampai verifikasi |
| [Konektor antar-agen](panduan/konektor-antar-agen.md) | C-lite bicara dengan Hermes dan agen lain lewat A2A, WireGuard atau Tailscale |
| [Aplikasi Android](../apps/android/README.md) | Build dan menyambungkan aplikasi Android ke `clite-rust serve` |

## Referensi

Untuk dicari saat dibutuhkan.

| Dokumen | Isi |
| --- | --- |
| [CLI](referensi/cli.md) | Setiap perintah `clite-rust` dengan argumen dan opsinya (dibuat otomatis dari `--help`) |
| [Konfigurasi](referensi/konfigurasi.md) | Kunci `config.yaml`, nilai bawaan, dan artinya |

## Rancangan

Cara kerja di dalam, dan alasan di balik keputusan.

| Dokumen | Isi |
| --- | --- |
| [Arsitektur](rancangan/arsitektur.md) | Peta crate dan alur satu giliran |
| [Konektor antar-agen](rancangan/konektor-antar-agen.md) | Rancangan A2A: jaringan, identitas, siklus tugas, izin |
| [RelayDesk](rancangan/relaydesk.md) | Rancangan (belum dibangun): RelayDesk sebagai modul opsional lewat MCP, izin, lease, versi |

## Lainnya

- [Roadmap](../ROADMAP.md): pekerjaan yang masih terbuka
- [Changelog](../CHANGELOG.md): perubahan per versi
- [Berkontribusi](../CONTRIBUTING.md)
