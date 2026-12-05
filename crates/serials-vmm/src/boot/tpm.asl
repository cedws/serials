DefinitionBlock ("", "SSDT", 2, "SERIAL", "SERLTPM", 1)
{
    Scope (\_SB)
    {
        Device (TPM0)
        {
            Name (_HID, "MSFT0101")
            Name (_UID, Zero)
            Name (_CRS, ResourceTemplate ()
            {
                Memory32Fixed (ReadWrite, 0x09040000, 0x1000)
            })
        }
    }
}
