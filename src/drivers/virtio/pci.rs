use alloc::vec::{self, Vec};

use crate::{pat::CacheType::Uncached, vmm::ioremap};

pub struct Virtio{
    cap_vndr: u8,
    cap_next: u8,
    cfg_type: u8,
    bar: u8,
    offset: u32,
    length: u32,
    notify_mult: u32,
}

pub struct VirtioPci {
    common:  u64,
    notify: u64,
    isr: u64,
    device_cfg: u64,
    notify_mult: u32,
}


pub fn find(device_id: u16) -> Option<crate::pci::Device>
{
    let device = crate::pci::find(0x1Af4,device_id)?;
    device.enable_bus_master();
    Some(device)
}

pub fn read_capabilty(d: &crate::pci::Device) -> Option<Vec<Virtio>>
{
    let capabilites = d.capabilities();
    let mut virt = Vec::new();
    for (id,off) in capabilites
    {
        if id == 0x09
        {
            let cap_v = d.read8(off+0);
            let cap_n = d.read8(off+1);
            let cfg = d.read8(off+3);
            let bar = d.read8(off+4);
            let offset = d.read(off+8);
            let length = d.read(off+12);
            let notify = if cfg == 2 { d.read(off+16)} else {0};
            let  v = Virtio {
                cap_vndr: cap_v,
                cap_next:cap_n,
                cfg_type: cfg,
                bar:  bar,
                offset: offset,
                length: length,
                notify_mult: notify,
            };
            virt.push(v);
        }
    }
    Some(virt)

}

pub fn map(d:&crate::pci::Device,c: &Vec<Virtio>) -> Option<VirtioPci>
{
    let mut common = 0;
    let mut notify = 0;
    let mut isr = 0;
    let mut device_cfg = 0;
    let mut notify_mult = 0;
    for v in c{
        let phys_addr = d.bar_address(v.bar)? + v.offset as u64;
        let virtual_addr = ioremap(phys_addr as u64, v.length as u64, Uncached).ok()?;

        match v.cfg_type{
            1 => common = virtual_addr,
            2 => {notify = virtual_addr; notify_mult = v.notify_mult},
            3 => isr = virtual_addr,
            4 => device_cfg = virtual_addr,
            _ => {}
        }
    }

    if common == 0 || notify ==0 || isr == 0 {return None;}
    Some(VirtioPci { common, notify, isr, device_cfg, notify_mult, })
}