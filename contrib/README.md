# CSR8510HideFromBT.kext (Codeless OpenCore Kext)

Kext tanpa kode biner (*codeless*, hanya `Contents/Info.plist`) untuk menyembunyikan dongle klon CSR8510 (`0a12:0001`, `bcdDevice 0x8891` / `34961`) dari `bluetoothd` macOS agar tidak bentrok dengan Bluetooth internal Intel (`0x8087:0x0A2B`).

> **Status uji: Terverifikasi di macOS 26.7.3 (28 Des 2026).** Kext terpasang di EFI dan aktif pasca-reboot: IOKit melaporkan `"bDeviceClass" = 254` untuk CSR8510 sehingga `bluetoothd` melewatinya, Bluetooth internal Intel tetap `State: On` dengan `bluetoothExternalDongleFailed = %00`, dan `nusb`/`bt-usb` tetap membuka dongle `0a12:0001` normal (terbukti di verifikasi live M4).

## Tujuan & Mekanisme

Pada Hackintosh dengan `IntelBluetoothFirmware` + `BlueToolFixup`, Bluetooth internal Intel (`0x8087:0x0A2B`) sendiri berjalan lewat jalur `THIRD_PARTY_DONGLE`. Dari hasil disassembly `/usr/sbin/bluetoothd` (`bm3_usb::Found_USB_Dongle` dan `bm3_usb::GetProductAndVendorID`):

- `bluetoothd` membaca properti IOKit `bDeviceClass` dan hanya meloloskan perangkat dengan nilai `0xE0` (224), `0xEF` (239), atau `0xFF` (255).
- Saat dongle CSR8510 (`bDeviceClass = 224`, `idVendor = 0x0A12`) tercolok, ia menimpa kandidat `THIRD_PARTY_DONGLE` milik Intel internal ketika `bluetoothd` menyala, restart, atau bangun dari sleep. Inisialisasi Apple HCI ke klon CSR8510 gagal lalu menulis `bluetoothExternalDongleFailed = %01` ke NVRAM sehingga BT internal ikut mati (`State: Off`, `Address: NULL`).

Kext ini memakai driver bawaan Apple `com.apple.driver.AppleUSBHostMergeProperties` untuk menyuntikkan **`bDeviceClass = 254` (`0xFE`)** hanya pada `idVendor = 2578` (`0x0A12`), `idProduct = 1` (`0x0001`), `bcdDevice = 34961` (`0x8891`):

- `bluetoothd` langsung melewati CSR8510 di gerbang `bDeviceClass`, sehingga BT internal Intel tetap satu-satunya kandidat `THIRD_PARTY_DONGLE`.
- `AppleUSBHostMergeProperties` tidak mengklaim interface USB, dan `bt-usb` (`nusb`) hanya mencocokkan `vendor_id == 0x0A12 && product_id == 0x0001` (tanpa mengecek `bDeviceClass`), sehingga `receiver` tetap bisa memakai dongle secara penuh.

## Cara Pasang di OpenCore

1. Salin folder `CSR8510HideFromBT.kext` ke `EFI/OC/Kexts/CSR8510HideFromBT.kext`.
2. Tambahkan entri berikut di `EFI/OC/config.plist` → `Kernel` → `Add` (atau jalankan *OC Snapshot* di ProperTree):
   - `Arch`: `x86_64`
   - `BundlePath`: `CSR8510HideFromBT.kext`
   - `Comment`: `Hide CSR8510 clone from macOS bluetoothd`
   - `Enabled`: `true`
   - `ExecutablePath`: `""` *(kosong, codeless kext)*
   - `MaxKernel`: `""`
   - `MinKernel`: `""`
   - `PlistPath`: `Contents/Info.plist`
3. Sebelum atau sesudah reboot, pastikan flag NVRAM bersih:
   ```bash
   sudo nvram bluetoothExternalDongleFailed=%00
   ```
4. Reboot.

## Verifikasi Setelah Reboot

1. **Cek properti IOKit CSR8510:**
   ```bash
   ioreg -r -n "BT DONGLE10" | grep -E "bDeviceClass|idVendor|idProduct"
   ```
   Target: `"bDeviceClass" = 254` (bukan `224`).
2. **Uji toggle Bluetooth internal saat CSR8510 tercolok (Off → On), lalu cek:**
   ```bash
   system_profiler SPBluetoothDataType | head -n 20
   nvram bluetoothExternalDongleFailed
   ```
   Target: `State: On`, `Address` bukan `NULL`, dan `bluetoothExternalDongleFailed` tetap `%00`.
3. **Pastikan akses userspace `nusb` tetap normal:**
   Jalankan `receiver` atau `hci-probe` dan pastikan dongle `0a12:0001` tetap terbuka dan terinisialisasi normal.

## Rollback

Ubah `Enabled` menjadi `false` pada entri `CSR8510HideFromBT.kext` di `EFI/OC/config.plist`, lalu reboot.
