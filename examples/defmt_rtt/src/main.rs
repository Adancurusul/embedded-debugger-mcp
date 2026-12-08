#![no_std]
#![no_main]

use cortex_m_rt::entry;
use defmt_rtt as _;
use panic_halt as _;

#[entry]
fn main() -> ! {
    defmt::info!("defmt RTT demo ready");
    let mut n: u32 = 0;
    loop {
        defmt::info!("tick {=u32}", n);
        n = n.wrapping_add(1);
        cortex_m::asm::delay(8_000_000);
    }
}
