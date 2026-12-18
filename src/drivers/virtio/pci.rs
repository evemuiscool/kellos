use alloc::vec::{self, Vec};

use crate::pipe::new;


pub struct Virtio{
    cap_vndr: u8,
    cap_next: u8,
    cfg_type: u8,
    bar: u8,
    offset: u32,
    length: u32,
}




pub fn find(device_id: u16) -> Option<crate::pci::Device>
{
    let device = crate::pci::find(0x1Af4,device_id)?;
    device.enable_bus_master();
    Some(device)
}

pub fn read_capabilty(d: crate::pci::Device) -> Option<Vec<Virtio>>
{
    let capabilites = d.capabilities();
    let mut virt = Vec::new();
    for i in &capabilites
    {
        if(i.0 == 0x09)
        {
            let cap_v = d.read(0) as u8;
            let cap_n = d.read(1) as u8;
            let cfg = d.read(3) as u8 ;
            let bar = d.read(4) as u8;
            let offset = d.read(8);
            let length = d.read(12);
            let  v = Virtio {
                cap_vndr: cap_v,
                cap_next:cap_n,
                cfg_type: cfg,
                bar:  bar,
                offset: offset,
                length: length,
            };
            virt.push(v);
        }
    }
    Some(virt)

}