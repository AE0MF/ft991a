/* Copyright 2026 Matt Franklin. Licensed under the Apache License, Version 2.0; see LICENSE. */
/* nRF52840 Pro Micro / nice!nano with the Adafruit UF2 bootloader and
 * SoftDevice S140 6.1.1 (check INFO_UF2.TXT on the bootloader drive).
 * The MBR and SoftDevice occupy flash below 0x26000; the application
 * starts there. The SoftDevice is never enabled, so it forwards every
 * interrupt to this image's vector table. The UF2 bootloader sits at
 * 0xF4000. The MBR reserves the first 8 bytes of RAM. */
MEMORY {
    FLASH : ORIGIN = 0x00026000, LENGTH = 0xF4000 - 0x26000
    RAM   : ORIGIN = 0x20000008, LENGTH = 256K - 8
}
