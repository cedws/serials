DefinitionBlock ("", "DSDT", 2, "SERIAL", "SERLDSDT", 1)
{
    Scope (\_SB)
    {
        // Processor devices are in the CPU SSDT built by acpi.rs, one per
        // vCPU.

        Device (COM1)
        {
            Name (_HID, "ARMH0011")
            Name (_UID, Zero)
            Name (_CCA, One)
            Name (_STA, 0x0F)
            Name (_CRS, ResourceTemplate ()
            {
                Memory32Fixed (ReadWrite, 0x09000000, 0x00001000)
                Interrupt (ResourceConsumer, Level, ActiveHigh, Exclusive) { 33 }
            })
        }

        Device (PCI0)
        {
            Name (_HID, EisaId ("PNP0A08"))
            Name (_CID, EisaId ("PNP0A03"))
            Name (_SEG, Zero)
            Name (_BBN, Zero)
            Name (_UID, Zero)
            Name (_CCA, One)
            Name (_PRT, Package ()
            {
                Package () { 0x0001FFFF, 0, Zero, 64 },
                Package () { 0x0002FFFF, 0, Zero, 65 },
                Package () { 0x0003FFFF, 0, Zero, 66 },
                Package () { 0x0004FFFF, 0, Zero, 67 },
                Package () { 0x0005FFFF, 0, Zero, 68 },
                Package () { 0x0006FFFF, 0, Zero, 69 },
                Package () { 0x0007FFFF, 0, Zero, 70 },
                Package () { 0x0008FFFF, 0, Zero, 73 },
                Package () { 0x0009FFFF, 0, Zero, 72 }
            })
            Name (_CRS, ResourceTemplate ()
            {
                WordBusNumber (ResourceProducer, MinFixed, MaxFixed, PosDecode,
                    0, 0, 0xFF, 0, 0x100)
                DWordMemory (ResourceProducer, PosDecode, MinFixed, MaxFixed,
                    NonCacheable, ReadWrite, 0, 0x3F000000, 0x3FFFFFFF,
                    0, 0x01000000)
            })
        }
    }
}
