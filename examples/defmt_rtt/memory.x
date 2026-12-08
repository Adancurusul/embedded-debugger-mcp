/* Starting point for an STM32F4-class part (for example STM32F407VGTx).
 * Replace FLASH/RAM with the map from your chip before flashing.
 */
MEMORY
{
  FLASH : ORIGIN = 0x08000000, LENGTH = 1024K
  RAM   : ORIGIN = 0x20000000, LENGTH = 128K
}
