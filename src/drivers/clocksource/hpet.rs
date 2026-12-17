use core::result;

const CAPABLITIES: u64 = 0x000;
const CONFIG: u64 = 0x010;
const COUNTER: u64 = 0x0F0;

pub struct Hpet 
{
    pub reg: u64,  //virtual address
    pub period_fs: u64, //femtoseconds per tick from CAPABILITES
}

impl Hpet {

    fn read(&self,offset:u64) ->  u64{
        unsafe { core::ptr::read_volatile((self.reg+offset) as *const u64)}
    }
    fn write(&self,offset:u64, data: u64){
        unsafe { core::ptr::write_volatile(((self.reg+offset)as *mut u64) ,data)}
    }
}
 fn find() -> Option<u64>{
        let acpi = crate::acpi::get()?;
        let hpet = acpi.hpet?;
        Some(hpet.address)
}

 fn map(physAddr: u64) -> Option<u64>{
        let virtualAddr = crate::vmm::ioremap(physAddr,0x400, crate::pat::CacheType::Uncached).ok()?;  //virtally map this address to virtual addr space
        Some(virtualAddr)
}

fn init() -> Option<u64>
{
    let physAddr = find()?;
    let mapped = map(physAddr)?;
    
    Some(mapped)
}