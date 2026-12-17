use core::result;

use spin::Once;

use crate::serial_println;


static HPET:Once<Hpet> = Once::new();

const CAPABLITIES: u64 = 0x000;
const CONFIG: u64 = 0x010;
const COUNTER: u64 = 0x0F0;


fn find() -> Option<u64>{
        let acpi = crate::acpi::get()?;
        let hpet = acpi.hpet?;
        Some(hpet.address)
}
fn map(physAddr: u64) -> Option<u64>{
        let virtualAddr = crate::vmm::ioremap(physAddr,0x400, crate::pat::CacheType::Uncached).ok()?;  //virtally map this address to virtual addr space
        Some(virtualAddr)
}

pub fn now_ns() -> Option<u64>{
    let hpet = HPET.get()?;
    Some(hpet.ns())
}

pub struct Hpet 
{
    pub reg: u64,  //virtual address
    pub period_fs: u64, //femtoseconds per tick from CAPABILITES
}

impl Hpet {

    fn new(phys:u64) -> Option<Hpet>{
        let mapped: u64 = map(phys)?;
        let h = Hpet {reg: mapped,period_fs: 0};    //create temp hpet with a 0 period fs while we grab it
        let period_fs = h.read(CAPABLITIES) >> 32;
        let hpet = Hpet{reg: mapped, period_fs:period_fs};

        Some(hpet)
    }
    fn read(&self,offset:u64) ->  u64{
        unsafe { core::ptr::read_volatile((self.reg+offset) as *const u64)}
    }
    fn write(&self,offset:u64, data: u64){
        unsafe { core::ptr::write_volatile(((self.reg+offset)as *mut u64) ,data)}
    }
    fn ns(&self) -> u64
    {
        let ticks = self.read(COUNTER);
        return ((ticks as u128 * self.period_fs as u128) / 1_000_000) as u64  //ticks returns fentoseconds so we convert to nano seconds
     }

}




pub(crate) fn init() -> Option<()>
{
    let physAddr = find()?;
    let hpet = Hpet::new(physAddr)?;
    let config = hpet.read(CONFIG); //read config
    hpet.write(CONFIG, config | 1); //set bit 0 to 1 using OR. This enables it.
    serial_println!("[hpet] at {:#X}, period {} fs",physAddr,hpet.period_fs);

    HPET.call_once(||hpet);
    Some(())
}

/// init ran at boot (init_platform) and found a sane HPET: the spec allows a period of
/// at most 100 ns (100,000,000 fs), and 0 would mean nothing is there.
#[test_case]
fn hpet_was_found_with_a_valid_period() {
    let hpet = HPET.get().expect("no HPET: init didn't find, map or store it");
    assert!(hpet.period_fs > 0 && hpet.period_fs <= 100_000_000, "period {} fs", hpet.period_fs);
    assert!(hpet.read(CONFIG) & 1 != 0, "ENABLE bit not set");
}

/// The counter runs: two reads with a spin between them go up.
#[test_case]
fn hpet_counter_goes_up() {
    let a = now_ns().expect("no HPET");
    for _ in 0..100_000 { core::hint::spin_loop(); }
    let b = now_ns().expect("no HPET");
    assert!(b > a, "counter didn't move: {} then {}", a, b);
}

/// The ticks-to-nanoseconds maths is right: over 50 ms, the HPET and the kernel's own
/// clock (the TSC, calibrated separately at boot) agree to within 25%.
#[test_case]
fn hpet_agrees_with_the_tsc_clock() {
    let (h0, t0) = (now_ns().expect("no HPET"), crate::time::monotonic_ns());
    crate::time::delay_ms(50);
    let (h1, t1) = (now_ns().expect("no HPET"), crate::time::monotonic_ns());
    let (hpet, tsc) = (h1 - h0, t1 - t0);
    assert!(hpet > tsc * 3 / 4 && hpet < tsc * 5 / 4, "HPET says {} ns, TSC says {} ns", hpet, tsc);
}
