

pub fn find()
{
    let device = pci::find(0x1Af4,0x1005);
    device::enable_bus_master();

}