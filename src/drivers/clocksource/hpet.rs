use core::result;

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


pub struct Hpet 
{
    pub reg: u64,  //virtual address
    pub period_fs: u64, //femtoseconds per tick from CAPABILITES
}

impl Hpet {

    fn new(phys:u64) -> Option<u64>{
        let mapped: u64 = map(phys)?;
        Some(mapped)
    }
    fn read(&self,offset:u64) ->  u64{
        unsafe { core::ptr::read_volatile((self.reg+offset) as *const u64)}
    }
    fn write(&self,offset:u64, data: u64){
        unsafe { core::ptr::write_volatile(((self.reg+offset)as *mut u64) ,data)}
    }

}


fn init() -> Option<u64>
{
    let physAddr = find()?;
    let mapped = Hpet::new(physAddr)?;
    let h = Hpet {reg: mapped,period_fs: 0};
    let period_fs = h.read(CAPABLITIES);
    let newH = Hpet{reg: mapped, period_fs:period_fs};

    Some(physAddr)
}