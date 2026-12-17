const CAPABLITIES: u64 = 0x000;
const CONFIG: u64 = 0x010;
const COUNTER: u64 = 0x0F0;

pub struct Hpet 
{
    pub address: u8,
    pub virtualAddr: u8,
    pub number: u8,
    pub min_tick: u16,
}

impl Hpet {

    fn find() -> Option<u64>
    {
        address = crate::acpi::get().hpet;
        let x = match addr 
        {
            some(v) => v,
            None => return none,
        };
    }

    fn map() -> option<u64>
    {
         virtualAddr = crate::vmm::ioremap(addr,0x400, crate::pat::CacheType::Uncached)?;  //virtally map this address to virtual addr space
        some(virtualAddr)
    }

    fn read(&self, offset:u64) -> u64{
        unsafe { core::ptr::read_volatile(virtualAddr+offset) as *const u64}
    }
    fn write(&self, offset:u64, data: u64)
    {
        unsafe { core::ptr::write_volatile(virtualAddr+offset,data)}
    }
}

fn init()
{
    let addr = find()?;  //phsycial address
    




}