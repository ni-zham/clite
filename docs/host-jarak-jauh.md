# Host jarak jauh: SSH dan WinRM

C-lite bisa menjalankan perintah dan membaca atau mengubah file di mesin lain yang terdaftar di
`hosts:` pada `config.yaml`. Tool `terminal`, `read_file`, `write_file`, `patch`, dan
`search_files` punya argumen `host` (muncul hanya bila `hosts:` berisi mesin). Tanpa `host`, semua
tetap di mesin ini.

| Mesin | Transport | Perintah dibaca sebagai |
| --- | --- | --- |
| Linux, macOS, BSD | SSH (program `ssh` sistem, satu koneksi bersama per tugas) | shell POSIX |
| Windows dengan OpenSSH Server | SSH, `os: windows` | PowerShell (atau cmd) |
| Windows dengan WinRM | WinRM (`transport: winrm`), tanpa program tambahan | PowerShell (atau cmd) |

## Contoh

```yaml
hosts:
  vm-db:
    address: vm-db                # nama Tailscale, IP, atau alias ~/.ssh/config
    user: deploy
    key: ~/.ssh/id_ed25519        # path di mesin ini, bukan isi kuncinya
    cwd: /srv
    role: PostgreSQL utama

  win-build:
    address: win-build
    transport: winrm              # ssh (bawaan) atau winrm; winrm berarti os: windows
    user: KANTOR\deploy           # DOMAIN\user, user@domain, atau user lokal
    scheme: https                 # https (bawaan, port 5986) atau http (port 5985)
    auth: ntlm                    # ntlm (bawaan) atau basic (hanya https)
    cert_sha256: 3f2a...          # SHA-256 sertifikat self-signed host itu (atau ca_cert: file PEM)
    password_source: keyring      # env (bawaan) atau keyring
    shell: powershell             # powershell (bawaan) atau cmd
    cwd: C:\work

  win-ssh:
    address: win-ssh
    user: deploy
    os: windows                   # OpenSSH bawaan Windows; perintah lewat PowerShell
```

## WinRM

- `https` (5986): TLS membawa pesan, NTLMv2 mengautentikasi koneksi dan diikat ke kanal TLS
  (Extended Protection). Matikan pengikatan dengan `channel_binding: false` hanya bila host
  menolaknya. Sertifikat self-signed dipercaya dengan mem-pin SHA-256-nya (`cert_sha256`), atau
  lewat `ca_cert` (file PEM CA yang menandatanganinya). Tanpa keduanya, akar sistem yang dipakai.
- `http` (5985): setiap pesan disegel dan ditandatangani dengan sesi NTLM, sama seperti klien
  Windows sendiri. `auth: basic` lewat `http` ditolak karena kata sandi akan lewat tanpa enkripsi.
- Kerberos dan CredSSP belum didukung.
- Satu shell WinRM dibuka per tugas dan dipakai ulang, lalu dihapus saat tugas selesai.
- Proses latar (`background: true`) belum didukung di mesin Windows.

Di host Windows, aktifkan WinRM (sekali, sebagai administrator):

```powershell
Enable-PSRemoting -Force
# HTTPS dengan sertifikat sendiri:
$c = New-SelfSignedCertificate -DnsName win-build -CertStoreLocation Cert:\LocalMachine\My
New-Item -Path WSMan:\localhost\Listener -Transport HTTPS -Address * -CertificateThumbPrint $c.Thumbprint -Force
(Get-FileHash -Algorithm SHA256 -InputStream ([IO.MemoryStream]::new($c.RawData))).Hash   # isi cert_sha256
```

## Kata sandi

Kata sandi host tidak pernah ditulis di `config.yaml`, `.env`, log, atau memori. Kunci `password`
di bawah sebuah host membuat host itu menolak tersambung. Dua sumber yang diterima:

- `password_source: env` (bawaan): variabel environment proses, yang Anda `export` sebelum
  menjalankan `clite-rust`. Nama bawaannya `CLITE_HOST_<NAMA>_PASSWORD` (huruf besar, selain huruf
  dan angka jadi `_`), atau sebut sendiri dengan `password_env`. File `.env` sengaja tidak dibaca.
- `password_source: keyring`: keyring OS (Windows Credential Manager, macOS Keychain, Secret
  Service di Linux). Simpan dengan `clite-rust hosts login <nama>` (diketik tanpa echo), hapus
  dengan `clite-rust hosts logout <nama>`. Server Linux tanpa desktop biasanya tidak punya Secret
  Service; pakai `env` di sana.

Kata sandi hanya ditahan di memori selama sesi berjalan, dan nilainya disensor dari apa pun yang
dibaca model.

## Persetujuan di mesin lain

Gerbang izin yang sama berlaku, ditambah beberapa aturan yang selalu ditanya:

| Apa | Kunci | Ditanya |
| --- | --- | --- |
| Perintah yang merusak data, menimpa file, atau tak terbaca (POSIX) | kunci pola shell biasa | seperti di mesin ini |
| Menjadi root: `sudo`, `su`, `doas`, `pkexec`, `run0` | `remote_root` | setiap kali, juga di mode auto, tidak pernah diingat |
| PowerShell/cmd: hapus, timpa, format disk, git yang membuang kerja, SQL drop | `ps_delete`, `ps_overwrite`, `ps_disk`, `ps_git`, `ps_sql` | ya (bisa diingat untuk sesi) |
| PowerShell/cmd: jalan sebagai administrator/SYSTEM (`-Verb RunAs`, `runas`, `psexec -s`) | `ps_elevate` | setiap kali, tidak pernah diingat |
| PowerShell/cmd yang tidak bisa dibaca dulu (`-EncodedCommand`, `iex` dinamis, unduhan ke `iex`) | `ps_unreadable` | ya |
| Pengaturan dan kredensial C-lite di mesin itu (`.clite-rust`, `.clite`, CLI `clite-rust`) | `agent_settings_access` | setiap kali |
| `write_file` menimpa file yang sudah ada lewat `host` | `host_file_overwrite` | ya |
| `patch` menghapus file lewat `host` | `host_file_delete` | ya |

Perintah PowerShell/cmd lebih dari 20000 karakter ditolak. Mode plan hanya mengizinkan perintah
baca (`Get-*`, `dir`, `type`, dan sejenisnya). Akun yang dipakai WinRM menentukan hak di mesin itu:
akun administrator lokal sudah berjalan dengan hak penuh, jadi pakai akun biasa bila tidak perlu.

## Perintah

```bash
clite-rust hosts                 # daftar mesin
clite-rust hosts check [nama..]  # sambung dan jalankan perintah ringan
clite-rust hosts login win-build # simpan kata sandi ke keyring OS
clite-rust hosts logout win-build
```

Perubahan file lewat `host` dicatat di checkpoint seperti biasa, dan `/rollback` mengembalikannya
lewat koneksi baru ke mesin yang sama.
