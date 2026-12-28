# Kebijakan keamanan

## Versi yang didukung

Perbaikan keamanan hanya dibuat untuk branch `main`. Belum ada rilis bertanda versi yang
dipelihara terpisah.

## Melaporkan celah

Jangan membuka issue publik untuk celah keamanan. Laporkan secara privat lewat
[GitHub Security Advisories](https://github.com/ni-zham/clite/security/advisories/new)
(tab **Security**, lalu **Report a vulnerability**).

Sertakan:

- bagian yang terdampak (misalnya gerbang persetujuan, server HTTP, gateway, MCP server,
  konektor antar-agen);
- langkah untuk mengulang, atau contoh minimal;
- dampak yang Anda perkirakan.

Laporan akan dikonfirmasi dan ditindaklanjuti secepatnya; detailnya diumumkan setelah perbaikan
tersedia.

## Ruang lingkup

Yang termasuk celah, antara lain:

- aksi yang seharusnya ditanyakan atau ditolak oleh gerbang persetujuan tetapi lolos (termasuk
  lewat prompt injection dari file, halaman web, atau hasil tool);
- akses ke server (`serve`, `mcp serve`, `agents serve`) tanpa token yang sah;
- token, API key, atau isi `.env` yang bocor ke log, transkrip, atau klien lain;
- pengguna gateway yang belum dipasangkan bisa memerintah agent.

Mode bypass (`--dangerously-skip-approvals`) sengaja tidak menanyakan apa pun; perilaku itu
sendiri bukan celah, kecuali penolakan keras (`approvals.deny` dan aturan bawaan) ikut terlewati.
