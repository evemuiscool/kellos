

pub fn init() -> Option<()>
{
    let device = crate::drivers::virtio::pci::find(0x1005)?;
    Some(())
}