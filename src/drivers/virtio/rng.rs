



pub fn init() -> Option<()>
{
    let device = crate::drivers::virtio::pci::find(0x1005)?;
    let caps = crate::drivers::virtio::pci::read_capabilty(&device)?;
    let virt = crate::drivers::virtio::pci::map(&device, &caps)?;
    
    Some(())
}