# Uji backend AsterOS sehat di salah satu port 8787..8796.
# Sehat = GET /api/health 200 dengan app=="asteros-backend" DAN
# GET /api/status 200 dengan nama=="AsterOS".
# Backend lama yang belum punya /api/health (404) diterima dengan
# peringatan, asal /api/status identitasnya benar — host memakai
# aturan yang sama. Keluaran: nomor port sehat di stdout.
# Keluar 1 bila tidak ada backend sehat dalam batas waktu.
# Panggil lewat proses anak (pwsh -File ...): exit di skrip yang
# dipanggil dengan & akan mematikan host PowerShell pemanggil.
# Diagnostik ke stderr, hanya nomor port ke stdout.
param(
    [int]$TimeoutSec = 60,
    [int]$PortAwal = 8787,
    [int]$PortAkhir = 8796
)

$deadline = (Get-Date).AddSeconds($TimeoutSec)
while ((Get-Date) -lt $deadline) {
    foreach ($port in $PortAwal..$PortAkhir) {
        try {
            $status = Invoke-RestMethod -Uri "http://127.0.0.1:$port/api/status" -TimeoutSec 2
        } catch {
            continue
        }
        if ($status.nama -ne "AsterOS" -or $status.backend -ne "terhubung") {
            continue
        }
        # Identitas status benar; verifikasi /api/health bila ada.
        try {
            $health = Invoke-RestMethod -Uri "http://127.0.0.1:$port/api/health" -TimeoutSec 2
            if ($health.app -ne "asteros-backend") {
                [Console]::Error.WriteLine("::error::/api/health di port $port app='$($health.app)', bukan asteros-backend")
                exit 1
            }
            [Console]::Error.WriteLine("Backend sehat di port $port (/api/health app=asteros-backend, /api/status nama=AsterOS)")
        } catch {
            $code = $null
            if ($_.Exception.Response) { $code = [int]$_.Exception.Response.StatusCode }
            if ($code -eq 404) {
                [Console]::Error.WriteLine("::warning::Backend di port $port belum punya /api/health (404); diterima lewat /api/status. Tambahkan endpoint /api/health {app: asteros-backend} di backend-rust.")
                [Console]::Error.WriteLine("Backend sehat di port $port (/api/status nama=AsterOS, /api/health belum ada)")
            } else {
                [Console]::Error.WriteLine("::error::/api/health di port $port gagal: $($_.Exception.Message)")
                exit 1
            }
        }
        Write-Output $port
        exit 0
    }
    Start-Sleep -Milliseconds 500
}
[Console]::Error.WriteLine("::error::Tidak ada backend AsterOS sehat di port $PortAwal-$PortAkhir dalam $TimeoutSec detik")
exit 1
