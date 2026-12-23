use super::*;
use crate::devices::neptune::{NEPTUNE_IRQ_LEVEL, NEPTUNE_IRQ_VECTOR};
use m68k::{CpuCore, CpuType, StepResult};

fn write_word(bus: &mut Bus, address: u32, value: u16) {
    bus.ram[address as usize..address as usize + 2].copy_from_slice(&value.to_be_bytes());
}

fn write_long(bus: &mut Bus, address: u32, value: u32) {
    bus.ram[address as usize..address as usize + 4].copy_from_slice(&value.to_be_bytes());
}

fn exception_bus() -> Bus {
    let mut bus = Bus::new(&MachineConfig::default(), 1024 * 1024);
    write_long(&mut bus, 0, 0x0008_0000);
    write_long(&mut bus, 4, 0x0000_0200);
    write_long(&mut bus, 2 * 4, 0x0000_0400);
    write_long(&mut bus, 3 * 4, 0x0000_0420);
    // bus-error handler: moveq #2,d7 / bra.s *
    write_word(&mut bus, 0x400, 0x7e02);
    write_word(&mut bus, 0x402, 0x60fe);
    // address-error handler: moveq #3,d7 / bra.s *
    write_word(&mut bus, 0x420, 0x7e03);
    write_word(&mut bus, 0x422, 0x60fe);
    bus
}

#[test]
fn model_masks_addresses() {
    let mut bus = Bus::new(&MachineConfig::default(), 1024 * 1024);
    bus.write_byte(0x0100_0020, 0x55);
    assert_eq!(bus.ram[0x20], 0x55);
    bus.model = MachineModel::X68030;
    assert!(bus.try_write_byte(0x0100_0020, 0x11).is_ok());
    assert_eq!(bus.try_read_byte(0x0100_0020).unwrap(), 0xff);
    bus.write_byte(0xff00_0020, 0x66);
    assert_eq!(bus.ram[0x20], 0x66);
}

#[test]
fn fresh_sram_uses_initialized_reserved_bytes() {
    let bus = Bus::new(&MachineConfig::default(), 1024 * 1024);
    assert!(bus.sram.iter().all(|&byte| byte == 0));
}

#[test]
fn sram_ram_size_word_reports_installed_memory() {
    let mut bus = Bus::new(&MachineConfig::default(), 4 * 1024 * 1024);
    assert_eq!(bus.read_word(SRAM_BASE + 8), 0x0040);
    assert_eq!(bus.read_byte(SRAM_BASE + 7), 0);
    assert_eq!(bus.read_byte(SRAM_BASE + 10), 0);
}

#[test]
fn missing_cgrom_uses_builtin_shinonome_and_allows_user_override() {
    let mut bus = Bus::new(&MachineConfig::default(), 1024 * 1024);
    // 未読込時は内蔵のパブリックドメイン東雲CGROMが読め、'A' (0x41) が非ゼロになる。
    let a_offset = CGROM_BASE + 0x3a800 + 0x41 * 16;
    assert!((0..16).any(|row| bus.try_read_byte(a_offset + row).unwrap() != 0));
    // 直後の$FC0000は未装着内蔵SCSI ROMのopen-bus窓。
    assert_eq!(bus.try_read_byte(CGROM_BASE + CGROM_SIZE).unwrap(), 0xff);
    // ユーザー指定CGROMを読み込むとそちらが優先される。
    bus.cgrom = vec![0xa5; CGROM_SIZE as usize];
    assert_eq!(bus.try_read_byte(CGROM_BASE + 123).unwrap(), 0xa5);
}

#[test]
fn mfp_gpip_exposes_horizontal_sync_edges() {
    let mut bus = Bus::new(&MachineConfig::default(), 1024 * 1024);
    assert_ne!(bus.read_io(MFP_BASE + 1).unwrap() & 0x80, 0);

    let until_sync = bus.scheduler.cycles_until_next_event();
    bus.tick(until_sync);
    assert_eq!(
        bus.read_io(MFP_BASE + 1).unwrap() & 0x80,
        0,
        "HSync pulse must become active-low so polling software can observe it"
    );

    let until_line_end = bus.scheduler.cycles_until_next_event();
    bus.tick(until_line_end);
    assert_ne!(
        bus.read_io(MFP_BASE + 1).unwrap() & 0x80,
        0,
        "HSync must return high at the scanline boundary"
    );
}

#[test]
fn opm_irq_drives_active_low_gpip3_and_mfp_edge() {
    let mut bus = Bus::new(&MachineConfig::default(), 1024 * 1024);
    assert_ne!(bus.read_io(MFP_BASE + 1).unwrap() & 0x08, 0);

    let mut write_ym = |register: u8, value: u8| {
        assert!(bus.write_io(YM_BASE + 1, register));
        assert!(bus.write_io(YM_BASE + 3, value));
    };
    write_ym(0x10, 0xff);
    write_ym(0x11, 3); // Timer A: 64 OPM clocks
    write_ym(0x14, 0x05); // load + Timer A IRQ enable
    bus.tick(160); // 10 MHz CPU / 4 MHz OPM

    assert_eq!(bus.read_io(MFP_BASE + 1).unwrap() & 0x08, 0);
    assert!(bus.devices.mfp.has_interrupt());

    bus.devices.mfp.write(0x03, 0x0e); // AER GPIP3 rising
    bus.devices.mfp.write(0x0d, 0); // IPRB clear
    assert!(bus.write_io(YM_BASE + 1, 0x14));
    assert!(bus.write_io(YM_BASE + 3, 0x15)); // status clear, timer remains loaded
    assert_ne!(bus.read_io(MFP_BASE + 1).unwrap() & 0x08, 0);
    assert!(bus.devices.mfp.has_interrupt());
}

#[test]
fn vertical_display_interrupt_respects_the_mfp_active_edge() {
    let mut bus = Bus::new(&MachineConfig::default(), 1024 * 1024);
    bus.devices.mfp.write(0x07, 0); // IERA: HSync/raster/timerを無効化
    bus.devices.mfp.write(0x09, 0x40); // IERB: GPIP4 (source 9)
    bus.devices.mfp.write(0x15, 0x40); // IMRB

    while !bus.devices.crtc.at_visible_start() {
        bus.tick(bus.scheduler.cycles_until_next_event());
    }
    assert!(!bus.devices.mfp.has_interrupt());
    for _ in 0..u32::from(bus.devices.crtc.v_total()) * 2 {
        if bus.devices.mfp.has_interrupt() {
            break;
        }
        bus.tick(bus.scheduler.cycles_until_next_event());
    }
    assert!(bus.devices.mfp.has_interrupt());

    bus.devices.mfp.write(0x0d, 0); // IPRB clear
    bus.devices.mfp.write(0x03, 0x16); // AER GPIP4 rising
    while !bus.devices.crtc.at_visible_start() {
        bus.tick(bus.scheduler.cycles_until_next_event());
    }
    assert!(bus.devices.mfp.has_interrupt());
}

#[test]
fn scanout_latches_each_line_before_raster_sprite_updates() {
    let mut bus = Bus::new(&MachineConfig::default(), 1024 * 1024);
    bus.devices.video.write(0x601, 0x40); // sprite/BG layer enable
    bus.devices.video.write(0x202, 0x11);
    bus.devices.video.write(0x203, 0x11);
    bus.sprite_ram.write(1, 16);
    bus.sprite_ram.write(3, 16);
    bus.sprite_ram.write(7, 3);
    bus.sprite_ram.write(0x8000, 0x10); // pattern 0, row 0
    bus.sprite_ram.write(0x8004, 0x10); // pattern 0, row 1
    bus.sprite_ram.write(0x808, 2);

    while bus.devices.crtc.visible_output_lines()[0] != Some(0) {
        let cycles = bus.scheduler.cycles_until_next_event();
        bus.tick(cycles);
    }
    bus.tick(bus.scheduler.cycles_until_next_event()); // visible末尾のHSYNCで0行目を確定
    assert_eq!(bus.scanout_frame[0], 0x1111);

    bus.devices.video.write(0x202, 0x22);
    bus.devices.video.write(0x203, 0x22);
    while bus.devices.crtc.visible_output_lines()[0] != Some(1) {
        let cycles = bus.scheduler.cycles_until_next_event();
        bus.tick(cycles);
    }
    bus.tick(bus.scheduler.cycles_until_next_event()); // 1行目を確定
    assert_eq!(bus.scanout_frame[0], 0x1111);
    assert_eq!(bus.scanout_frame[bus.scanout_width as usize], 0x2222);
}

#[test]
fn unchanged_scanout_is_reported_without_copying_pixels() {
    let mut bus = Bus::new(&MachineConfig::default(), 1024 * 1024);
    bus.scanout_width = 2;
    bus.scanout_height = 1;
    bus.scanout_frame[..2].copy_from_slice(&[0x1234, 0x5678]);
    let mut frame = vec![0; 2];

    bus.frame_boundary_pending = true;
    assert_eq!(bus.take_scanout(&mut frame, (2, 1)), Some((2, 1, Some((0, 0)))));
    assert_eq!(frame, [0x1234, 0x5678]);
    bus.frame_boundary_pending = true;
    assert_eq!(bus.take_scanout(&mut frame, (2, 1)), Some((2, 1, None)));
}

#[test]
fn printer_write_only_data_and_strobe_ports_capture_output() {
    let mut bus = Bus::new(&MachineConfig::default(), 1024 * 1024);
    assert!(bus.try_write_byte(PRINTER_BASE + 1, 0xa5).is_ok());
    assert!(bus.try_write_byte(PRINTER_BASE + 3, 0).is_ok());
    assert!(bus.try_write_byte(PRINTER_BASE + 3, 1).is_ok());
    assert_eq!(bus.drain_printer(), vec![0xa5]);
    assert!(bus.try_read_byte(PRINTER_BASE + 3).is_err());
}

#[test]
fn neptune_x_bus_window_and_irq2_vector_f9() {
    let mut bus = Bus::new(&MachineConfig::default(), 1024 * 1024);
    // 未装着時はバスエラー（未マップ）
    assert!(bus.try_read_byte(NEPTUNE_BASE + 0x201).is_err());

    bus.set_neptune_enabled(true);
    assert!(bus.try_read_byte(NEPTUNE_BASE + 0x201).is_ok());
    // リセット後も装着状態が維持される
    bus.reset();
    assert!(bus.try_read_byte(NEPTUNE_BASE + 0x201).is_ok());

    // 受信リング設定 + IMR有効化 + ブロードキャストフレーム投入 → IRQ2 / vector 0xF9
    assert!(bus.try_write_byte(NEPTUNE_BASE + 0x201, 0x21).is_ok());
    assert!(bus.try_write_byte(NEPTUNE_BASE + 0x203, 0x46).is_ok());
    assert!(bus.try_write_byte(NEPTUNE_BASE + 0x205, 0x80).is_ok());
    assert!(bus.try_write_byte(NEPTUNE_BASE + 0x207, 0x46).is_ok());
    assert!(bus.try_write_byte(NEPTUNE_BASE + 0x219, 0x04).is_ok()); // RCR accept broadcast
    assert!(bus.try_write_byte(NEPTUNE_BASE + 0x21f, 0x01).is_ok()); // IMR PRX
    assert!(bus.try_write_byte(NEPTUNE_BASE + 0x201, 0x61).is_ok());
    assert!(bus.try_write_byte(NEPTUNE_BASE + 0x20f, 0x47).is_ok());
    assert!(bus.try_write_byte(NEPTUNE_BASE + 0x201, 0x22).is_ok()); // STA

    let mut frame = vec![0xffu8; 60];
    frame[12] = 0x08;
    frame[13] = 0x06;
    assert!(bus.push_ethernet_rx(&frame));
    assert_eq!(bus.pending_irq(), NEPTUNE_IRQ_LEVEL);
    assert_eq!(
        bus.interrupt_acknowledge(NEPTUNE_IRQ_LEVEL),
        u32::from(NEPTUNE_IRQ_VECTOR)
    );
}

#[test]
fn area_set_blocks_user_mode_below_configured_boundary() {
    let mut bus = Bus::new(&MachineConfig::default(), 1024 * 1024);
    assert!(bus.write_io(AREA_BASE + 1, 2));
    bus.set_supervisor(false);
    assert!(bus.try_read_byte(0x5fff).is_err());
    assert!(bus.try_read_long(8).is_err());
    bus.set_supervisor(true);
    assert!(bus.try_read_long(8).is_ok());
    bus.set_supervisor(false);
    assert!(bus.try_read_byte(0x6000).is_ok());
    assert!(bus.write_io(AREA_BASE + 1, 0x0d));
    assert!(bus.try_read_byte(0x1_bfff).is_err());
    bus.set_supervisor(false);
    assert!(bus.try_read_byte(0x1_c000).is_ok());
    bus.set_supervisor(true);
    assert!(bus.try_read_byte(0x100).is_ok());
}

#[test]
fn reset_vectors_come_from_ipl_tail() {
    let mut bus = Bus::new(&MachineConfig::default(), 1024 * 1024);
    bus.ipl = vec![0; 0x20_000];
    bus.ipl[0x10_000] = 0x12;
    assert_eq!(bus.read_byte(0), 0x12);
    bus.release_reset_overlay();
    assert_eq!(bus.read_byte(0), 0);

    bus.write_long(0, 0x1234_5678);
    AddressBus::reset_devices(&mut bus);
    assert_eq!(
        bus.read_long(0),
        0x1234_5678,
        "guest RESET must not re-enable the boot vector overlay"
    );
}

#[test]
fn writes_to_rom_windows_are_acknowledged_and_ignored() {
    let mut bus = Bus::new(&MachineConfig::default(), 1024 * 1024);
    bus.ipl = vec![0xa5; 0x20_000];
    bus.cgrom = vec![0x5a; CGROM_SIZE as usize];
    assert!(bus.try_write_byte(0x00ff_fff6, 0).is_ok());
    assert!(bus.try_write_byte(CGROM_BASE + 7, 0).is_ok());
    assert_eq!(bus.ipl[0x1_fff6], 0xa5);
    assert_eq!(bus.cgrom[7], 0x5a);
}

#[test]
fn xvi_and_x68030_have_a_blank_internal_scsi_rom_window_when_unloaded() {
    for model in [MachineModel::X68000Xvi, MachineModel::X68030] {
        let mut config = MachineConfig::default();
        config.model = model;
        let mut bus = Bus::new(&config, 1024 * 1024);
        assert_eq!(bus.try_read_byte(0x00fd_fff6).unwrap(), 0xff);
        assert!(bus.try_write_byte(0x00fd_fff6, 0).is_ok());
    }
}

#[test]
fn eight_kib_scsi_rom_does_not_shadow_midi_on_x68030() {
    let mut x68030 = MachineConfig::default();
    x68030.model = MachineModel::X68030;
    let mut bus = Bus::new(&x68030, 1024 * 1024);
    bus.scsi_rom = vec![0x5a; 0x2000];
    assert_eq!(bus.try_read_byte(0x00fc_0000).unwrap(), 0x5a);
    assert_eq!(bus.try_read_byte(MIDI_BASE).unwrap(), 0);

    let mut xvi = MachineConfig::default();
    xvi.model = MachineModel::X68000Xvi;
    let mut bus = Bus::new(&xvi, 1024 * 1024);
    bus.scsi_rom = vec![0x5a; 0x2000];
    assert_eq!(bus.try_read_byte(0x00ea_0000).unwrap(), 0x5a);
    assert_eq!(bus.try_read_byte(0x00fd_fff6).unwrap(), 0xff);
}

#[test]
fn odd_word_access_takes_68000_address_error() {
    let mut bus = exception_bus();
    write_word(&mut bus, 0x200, 0x3039);
    write_long(&mut bus, 0x202, 1);
    let mut cpu = CpuCore::new();
    cpu.set_cpu_type(CpuType::M68000);
    cpu.reset(&mut bus);
    cpu.execute(&mut bus, 100);
    assert_eq!(cpu.d(7), 3);
    assert_eq!(cpu.sp(), 0x0008_0000 - 14);
}

#[test]
fn unmapped_access_takes_68000_bus_error() {
    let mut bus = exception_bus();
    write_word(&mut bus, 0x200, 0x1039);
    write_long(&mut bus, 0x202, 0x00a0_0000);
    let mut cpu = CpuCore::new();
    cpu.set_cpu_type(CpuType::M68000);
    cpu.reset(&mut bus);
    cpu.execute(&mut bus, 100);
    assert_eq!(cpu.d(7), 2);
    assert_eq!(cpu.sp(), 0x0008_0000 - 14);
}

#[test]
fn interrupt_mask_and_device_vector_are_honoured() {
    let mut bus = exception_bus();
    write_long(&mut bus, 0x40 * 4, 0x0000_0440);
    write_word(&mut bus, 0x200, 0x4e71);
    write_word(&mut bus, 0x202, 0x60fe);
    write_word(&mut bus, 0x440, 0x7e04);
    write_word(&mut bus, 0x442, 0x60fe);
    let mut cpu = CpuCore::new();
    cpu.set_cpu_type(CpuType::M68000);
    cpu.reset(&mut bus);
    cpu.set_sr_noint_nosp(0x2500);
    bus.devices.irq_level = 4;
    bus.devices.irq_vector = 0x40;
    cpu.set_irq(bus.pending_irq());
    cpu.step(&mut bus);
    assert_eq!(cpu.d(7), 0, "level 4 must be masked by SR level 5");
    bus.devices.irq_level = 6;
    cpu.set_irq(bus.pending_irq());
    cpu.step(&mut bus);
    cpu.step(&mut bus);
    assert_eq!(cpu.d(7), 4);
    assert_eq!(bus.pending_irq(), 0);
}

#[test]
fn accepted_interrupt_wakes_single_step_cpu_from_stop() {
    let mut bus = exception_bus();
    write_long(&mut bus, 0x40 * 4, 0x0000_0440);
    write_word(&mut bus, 0x200, 0x4e72);
    write_word(&mut bus, 0x202, 0x2000);
    write_word(&mut bus, 0x440, 0x7e04);
    let mut cpu = CpuCore::new();
    cpu.set_cpu_type(CpuType::M68000);
    cpu.reset(&mut bus);
    assert!(matches!(cpu.step(&mut bus), StepResult::Ok { .. }));
    assert_ne!(cpu.stopped, 0);

    bus.devices.irq_level = 6;
    bus.devices.irq_vector = 0x40;
    cpu.set_irq(bus.pending_irq());
    assert!(matches!(cpu.step(&mut bus), StepResult::Ok { .. }));
    assert_eq!(cpu.stopped, 0);
    assert_eq!(cpu.pc, 0x440);
    cpu.step(&mut bus);
    assert_eq!(cpu.d(7), 4);
}

#[test]
fn dma_moves_bytes_through_the_machine_bus() {
    let mut bus = Bus::new(&MachineConfig::default(), 1024 * 1024);
    bus.ram[0x100..0x104].copy_from_slice(&[1, 2, 3, 4]);
    bus.devices.dma.write(0x06, 0x05);
    bus.devices.dma.write(0x0a, 0);
    bus.devices.dma.write(0x0b, 4);
    bus.devices.dma.write(0x0d, 0);
    bus.devices.dma.write(0x0e, 1);
    bus.devices.dma.write(0x0f, 0);
    bus.devices.dma.write(0x15, 0);
    bus.devices.dma.write(0x16, 2);
    bus.devices.dma.write(0x17, 0);
    bus.devices.dma.write(0x07, 0x80);
    bus.tick(32);
    assert_eq!(&bus.ram[0x200..0x204], &[1, 2, 3, 4]);
    assert_eq!(bus.devices.dma.read(0), 0x80);
}

#[test]
fn adpcm_dma_waits_for_msm6258_byte_clock() {
    let mut bus = Bus::new(&MachineConfig::default(), 1024 * 1024);
    bus.ram[0x100..0x104].copy_from_slice(&[0x12, 0x34, 0x56, 0x78]);
    let base = 3 * 0x40;
    bus.devices.dma.write(base + 0x06, 0x04);
    bus.devices.dma.write(base + 0x0a, 0);
    bus.devices.dma.write(base + 0x0b, 4);
    for (offset, value) in 0x0000_0100u32.to_be_bytes().into_iter().enumerate() {
        bus.devices.dma.write(base + 0x0c + offset as u32, value);
    }
    for (offset, value) in (ADPCM_BASE + 3).to_be_bytes().into_iter().enumerate() {
        bus.devices.dma.write(base + 0x14 + offset as u32, value);
    }
    bus.devices.dma.write(base + 0x07, 0x80);
    assert!(bus.write_io(ADPCM_BASE + 1, 2));

    bus.tick(1_279);
    assert_eq!(bus.devices.dma.read(base + 0x0b), 4);
    bus.tick(1);
    assert_eq!(bus.devices.dma.read(base + 0x0b), 3);
    assert_eq!(bus.adpcm_diagnostics().2, 1);

    bus.tick(1_280 * 3);
    assert_eq!(bus.devices.dma.read(base) & 0x80, 0x80);
    assert_eq!(bus.adpcm_diagnostics().0, 4);
    assert_eq!(bus.adpcm_diagnostics().2, 4);
}

#[test]
fn dma_array_chain_loads_descriptors_from_guest_ram() {
    let mut bus = Bus::new(&MachineConfig::default(), 1024 * 1024);
    bus.ram[0x200] = 0x31;
    bus.ram[0x201] = 0x42;
    write_long(&mut bus, 0x100, 0x200);
    write_word(&mut bus, 0x104, 1);
    write_long(&mut bus, 0x106, 0x201);
    write_word(&mut bus, 0x10a, 1);

    bus.devices.dma.write(0x05, 0x08);
    bus.devices.dma.write(0x06, 0x05);
    bus.devices.dma.write(0x16, 0x03);
    bus.devices.dma.write(0x17, 0x00);
    bus.devices.dma.write(0x1b, 2);
    bus.devices.dma.write(0x1e, 0x01);
    bus.devices.dma.write(0x1f, 0x00);
    bus.devices.dma.write(0x07, 0x80);
    bus.service_dma_chain(0);
    bus.tick(32);

    assert_eq!(&bus.ram[0x300..0x302], &[0x31, 0x42]);
    assert_eq!(bus.devices.dma.read(0) & 0x80, 0x80);
}

#[test]
fn fdc_data_phase_transfers_through_hd63450_dma() {
    let mut bus = Bus::new(&MachineConfig::default(), 1024 * 1024);
    let mut disk = vec![0; 77 * 2 * 8 * 1024];
    for (index, byte) in disk[..1024].iter_mut().enumerate() {
        *byte = (index ^ (index >> 3)) as u8;
    }
    bus.media.insert(
        DriveId::Floppy(0),
        MediaImage::parse(crate::MediaFormat::Xdf, &disk, false).unwrap(),
    );
    bus.devices.dma.write(0x05, 0x80);
    bus.devices.dma.write(0x06, 0x04);
    bus.devices.dma.write(0x0a, 0x04);
    bus.devices.dma.write(0x0b, 0x00);
    for (offset, value) in [0x00, 0x00, 0x10, 0x00].into_iter().enumerate() {
        bus.devices.dma.write(0x0c + offset as u32, value);
    }
    for (offset, value) in FDC_BASE.to_be_bytes().into_iter().enumerate() {
        let value = if offset == 3 { 3 } else { value };
        bus.devices.dma.write(0x14 + offset as u32, value);
    }
    bus.devices.dma.write(0x07, 0x80);
    bus.tick(4096);
    assert_eq!(bus.devices.dma.read(0x0a), 0x04);
    assert_eq!(bus.devices.dma.read(0x0b), 0x00);
    assert_eq!(bus.devices.dma.read(0) & 0x08, 0x08);

    for byte in [0x06, 0, 0, 0, 1, 3, 1, 0x1b, 0xff] {
        assert!(bus.write_io(FDC_BASE + 3, byte));
    }
    bus.tick(4096);

    assert_eq!(&bus.ram[0x1000..0x1400], &disk[..1024]);
    assert_eq!(bus.devices.dma.read(0) & 0x80, 0x80);
}

#[test]
fn ioc_reports_and_vectors_fdc_and_hdd_interrupts() {
    let mut bus = Bus::new(&MachineConfig::default(), 1024 * 1024);
    assert!(bus.write_io(IOC_BASE + 1, 0x04));
    assert!(bus.write_io(IOC_BASE + 3, 0x44));
    assert!(bus.write_io(FDC_BASE + 3, 0x07));
    assert!(bus.write_io(FDC_BASE + 3, 0x00));
    assert_eq!(bus.pending_irq(), 1);
    assert_eq!(bus.read_io(IOC_BASE + 1).unwrap() & 0x80, 0x80);
    assert_eq!(bus.interrupt_acknowledge(1), 0x44);
    assert_eq!(
        bus.pending_irq(),
        0,
        "IOC acknowledge clears the latched request while FDC INT stays high"
    );
    assert_eq!(bus.read_io(IOC_BASE + 1).unwrap() & 0x80, 0x80);
    assert!(bus.write_io(FDC_BASE + 3, 0x08));
    assert_eq!(bus.read_io(FDC_BASE + 3), Some(0x20));
    assert_eq!(bus.read_io(FDC_BASE + 3), Some(0));
    assert_eq!(bus.read_io(IOC_BASE + 1).unwrap() & 0x80, 0);

    assert!(bus.write_io(FDC_BASE + 3, 0x07));
    assert!(bus.write_io(FDC_BASE + 3, 0x00));
    assert_eq!(bus.pending_irq(), 1);
    assert_eq!(bus.interrupt_acknowledge(1), 0x44);
    assert!(bus.write_io(FDC_BASE + 3, 0x08));
    assert_eq!(bus.read_io(FDC_BASE + 3), Some(0x20));
    assert_eq!(bus.read_io(FDC_BASE + 3), Some(0));

    assert!(bus.write_io(IOC_BASE + 1, 0x02));
    bus.notify_media_change(DriveId::Floppy(3));
    assert_eq!(bus.pending_irq(), 1);
    assert_eq!(bus.read_io(IOC_BASE + 1).unwrap() & 0x40, 0x40);
    assert_eq!(bus.interrupt_acknowledge(1), 0x45);
    assert_eq!(bus.read_io(IOC_BASE + 1).unwrap() & 0x40, 0);

    assert!(bus.write_io(IOC_BASE + 1, 0x08));
    assert!(bus.write_io(HDC_BASE + 7, 0x01));
    assert!(bus.write_io(HDC_BASE + 3, 0));
    for byte in [0, 0, 0, 0, 0, 0] {
        assert!(bus.write_io(HDC_BASE + 1, byte));
    }
    assert_eq!(bus.pending_irq(), 1);
    assert_eq!(bus.read_io(IOC_BASE + 1).unwrap() & 0x10, 0x10);
    assert_eq!(bus.interrupt_acknowledge(1), 0x46);
    assert_eq!(bus.read_io(IOC_BASE + 1).unwrap() & 0x10, 0);
}

#[test]
fn hdc_register_window_matches_sasi_and_internal_scsi_models() {
    let mut original = Bus::new(&MachineConfig::default(), 1024 * 1024);
    assert!(original.read_io(HDC_BASE + 1).is_some());
    assert!(original.read_io(HDC_BASE + 0x21).is_none());
    original.scsi_rom = vec![0; 0x2000];
    assert!(original.read_io(HDC_BASE + 0x21).is_some());

    for model in [MachineModel::X68000Xvi, MachineModel::X68030] {
        let mut bus = Bus::new(
            &MachineConfig {
                model,
                ..MachineConfig::default()
            },
            1024 * 1024,
        );
        assert_eq!(bus.read_io(HDC_BASE + 1), Some(0xff));
        assert!(bus.write_io(HDC_BASE + 1, 0x55));
        assert!(bus.read_io(HDC_BASE + 0x21).is_some());
    }
}

#[test]
fn static_frame_skips_redraw_and_tracks_dirty_lines() {
    let mut bus = Bus::new(&MachineConfig::default(), 1024 * 1024);
    bus.write_io(VIDEO_BASE + 0x601, 0x20); // text layer enable
    bus.write_io(VIDEO_BASE + 0x202, 0x07);
    bus.write_io(VIDEO_BASE + 0x203, 0xc0);
    bus.write_mapped(TVRAM_BASE + 5 * 128, 0x80); // y=5, x=0

    let mut frame = vec![0u16; 768 * 512];
    while !bus.frame_boundary_pending {
        bus.tick(bus.scheduler.cycles_until_next_event());
    }
    let first = bus.take_scanout(&mut frame, (768, 512));
    assert_eq!(first, Some((768, 512, Some((5, 5)))));
    assert_eq!(frame[5 * 768], 0x07c0);

    while !bus.frame_boundary_pending {
        bus.tick(bus.scheduler.cycles_until_next_event());
    }
    assert!(bus.skip_scanout_render);
    assert_eq!(bus.take_scanout(&mut frame, (768, 512)), Some((768, 512, None)));

    bus.write_mapped(TVRAM_BASE + 20 * 128, 0x80);
    while !bus.frame_boundary_pending {
        bus.tick(bus.scheduler.cycles_until_next_event());
    }
    assert_eq!(
        bus.take_scanout(&mut frame, (768, 512)),
        Some((768, 512, Some((20, 20))))
    );
    assert_eq!(frame[20 * 768], 0x07c0);
}
