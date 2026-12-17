

pub fn find(device_id: u16) -> Option<crate::pci::Device>
{
    let _device = crate::pci::find(0x1Af4,device_id)?;
    _device.enable_bus_master();
    Some(_device)
}