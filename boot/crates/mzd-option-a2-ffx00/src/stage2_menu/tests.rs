// SPDX-License-Identifier: GPL-3.0-or-later
//! Offline state-machine, boot-store, storage-classifier, battery-guard, and carrier-arg tests
//! for Stage 2 interactive `mzd-boot`.

use super::session::refresh_menu_state_from_store;
use super::*;
use crate::fb_progress::FbProgressKind;
use crate::path_a::PathAProgressPhase;
use mzd_boot_layout::classifier::CmuStorageState;
use mzd_boot_layout::mzb1::{Mzb1ControlBlock, Mzb1NextAction};
use mzd_boot_layout::mzb1_io::write_mzb1_atomic_to_boot1;
use mzd_boot_layout::os_meta::{DefaultOs, OS_META_REL_PATH, OsMeta, save_os_meta_atomic};
use mzd_boot_menu::state::{
    CompleteKind, DEFAULT_COMPLETE_AUTO_RESTART_S, DefaultOsChoice, ErrorScreenKind, InitialScreen,
    MenuAction, MenuInput, MenuState, Screen, UsbBundleInfo,
};
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "mzd-stage2-test-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sample_installed_snapshot(name: &str, ver: &str, attempts: u8) -> Stage2BootSnapshot {
    Stage2BootSnapshot {
        os_meta: Some(OsMeta {
            id: Some("greenlight".to_string()),
            name: name.to_string(),
            version: Some(ver.to_string()),
            rootfs_tar_sha256: Some("b".repeat(64)),
            mzd_boot_version: Some("2.0.0".to_string()),
        }),
        default_os: DefaultOs::Custom,
        trial_pending: attempts > 0,
        boot_attempts: attempts,
        max_attempts: 3,
        mzd_boot_sha256: Some("a".repeat(64)),
        has_legacy_v1_mzb1: false,
    }
}

fn sample_usb_bundle(name: &str, ver: &str) -> UsbBundleInfo {
    UsbBundleInfo {
        bundle_dir: PathBuf::from("/run/mzd-boot/usb"),
        id: Some("greenlight".to_string()),
        name: name.to_string(),
        version: Some(ver.to_string()),
        kernel_path: PathBuf::from("/run/mzd-boot/usb/zImage"),
        kernel_sha256: "b".repeat(64),
        dtb_path: PathBuf::from("/run/mzd-boot/usb/imx6q-mazda-cmu.dtb"),
        dtb_sha256: "c".repeat(64),
        initramfs_path: Some(PathBuf::from("/run/mzd-boot/usb/initramfs.cpio")),
        initramfs_sha256: Some("d".repeat(64)),
        two_stage: None,
        rootfs_tar_sha256: Some("e".repeat(64)),
        cmdline: Some("console=ttymxc1,115200".to_string()),
        bundled_mzd_boot_sha256: None,
        bundled_mzd_boot_version: None,
        install_tips: Vec::new(),
    }
}

struct InMemoryBootControlStore {
    state: Option<Stage2BootSnapshot>,
    next_action: Option<Stage2BootIntent>,
    fail_save_default: bool,
    saved_defaults: Vec<DefaultOsChoice>,
}

impl InMemoryBootControlStore {
    fn empty() -> Self {
        Self {
            state: None,
            next_action: None,
            fail_save_default: false,
            saved_defaults: Vec::new(),
        }
    }

    fn with_state(st: Stage2BootSnapshot) -> Self {
        Self {
            state: Some(st),
            next_action: None,
            fail_save_default: false,
            saved_defaults: Vec::new(),
        }
    }
}

impl BootControlStore for InMemoryBootControlStore {
    fn load(&self) -> Result<Option<Stage2BootSnapshot>, String> {
        Ok(self.state.clone())
    }

    fn save_default_os(&mut self, choice: DefaultOsChoice) -> Result<(), String> {
        if self.fail_save_default {
            return Err("simulated write error".to_string());
        }
        if let Some(ref mut st) = self.state {
            st.default_os = choice_to_default_os(choice);
            self.saved_defaults.push(choice);
            Ok(())
        } else {
            Err("no boot state".to_string())
        }
    }

    fn consume_next_action(&mut self) -> Option<Stage2BootIntent> {
        self.next_action.take()
    }
}

type ScriptedMenuStep =
    Box<dyn FnMut(&mut MenuState, &mut dyn BootControlStore) -> Stage2MenuRunResult>;

struct ScriptedStage2Hw {
    storage_state: CmuStorageState,
    steps: VecDeque<ScriptedMenuStep>,
    screens_seen: Vec<Screen>,
    first_install_outcome: Option<Stage2ActionOutcome>,
    ab_update_outcome: Option<Stage2ActionOutcome>,
    restore_outcome: Option<Stage2ActionOutcome>,
    try_usb_result: Result<(), String>,
    boot_installed_result: Result<(), String>,
    boot_stock_result: Result<(), String>,
    rebooted: bool,
    actions_log: Vec<String>,
}

impl ScriptedStage2Hw {
    fn new() -> Self {
        Self {
            storage_state: CmuStorageState::BoneStockClean,
            steps: VecDeque::new(),
            screens_seen: Vec::new(),
            first_install_outcome: Some(Stage2ActionOutcome::Succeeded {
                watched_dev: Some(PathBuf::from("/dev/sda1")),
            }),
            ab_update_outcome: Some(Stage2ActionOutcome::Succeeded {
                watched_dev: Some(PathBuf::from("/dev/sda1")),
            }),
            restore_outcome: Some(Stage2ActionOutcome::Succeeded {
                watched_dev: Some(PathBuf::from("/dev/sda1")),
            }),
            try_usb_result: Ok(()),
            boot_installed_result: Ok(()),
            boot_stock_result: Ok(()),
            rebooted: false,
            actions_log: Vec::new(),
        }
    }

    fn push_inputs(
        &mut self,
        inputs: Vec<MenuInput>,
        usb_dev: Option<&str>,
        scratch_dev: Option<&str>,
    ) {
        self.push_inputs_with_battery(inputs, usb_dev, scratch_dev, None);
    }

    fn push_inputs_with_battery(
        &mut self,
        inputs: Vec<MenuInput>,
        usb_dev: Option<&str>,
        scratch_dev: Option<&str>,
        last_battery_mv: Option<u16>,
    ) {
        let usb_dev = usb_dev.map(PathBuf::from);
        let scratch_dev = scratch_dev.map(PathBuf::from);
        self.steps.push_back(Box::new(move |state, store| {
            for ev in &inputs {
                let prev = state.default_os;
                let act = state.handle_input(ev.clone());
                if let MenuAction::PersistDefaultOs(choice) = act {
                    if store.save_default_os(choice).is_err() {
                        state.default_os = prev;
                        state.status_notice = Some("Could not save default.".to_string());
                    } else {
                        state.status_notice = None;
                    }
                    continue;
                }
                if act != MenuAction::None {
                    return Stage2MenuRunResult {
                        action: act,
                        usb_dev: usb_dev.clone(),
                        scratch_dev: scratch_dev.clone(),
                        recovered_stock_toob: None,
                        last_battery_mv,
                    };
                }
            }
            Stage2MenuRunResult {
                action: MenuAction::Preempted,
                usb_dev: None,
                scratch_dev: None,
                recovered_stock_toob: None,
                last_battery_mv,
            }
        }));
    }
}

impl Stage2HardwareOps for ScriptedStage2Hw {
    fn classify_storage(&mut self) -> CmuStorageState {
        self.storage_state.clone()
    }

    fn run_menu_step(
        &mut self,
        state: &mut MenuState,
        initial_screen: InitialScreen,
        skip_initial_screen_override: bool,
        _watch_removed_dev: Option<&Path>,
        store: &mut dyn BootControlStore,
    ) -> Result<Stage2MenuRunResult, String> {
        if !skip_initial_screen_override {
            state.apply_initial_screen(initial_screen);
        }
        self.screens_seen.push(state.screen);
        let mut step = self.steps.pop_front().ok_or("no scripted step remaining")?;
        Ok(step(state, store))
    }

    fn execute_first_time_install(
        &mut self,
        bundle: &UsbBundleInfo,
        _usb_dev: Option<&Path>,
        _scratch_dev: Option<&Path>,
        _recovered_stock_toob: Option<&Path>,
    ) -> Stage2ActionOutcome {
        self.actions_log
            .push(format!("first_install:{}", bundle.name));
        self.first_install_outcome.take().unwrap()
    }

    fn execute_os_update(
        &mut self,
        bundle: &UsbBundleInfo,
        _usb_dev: Option<&Path>,
        _store: &mut dyn BootControlStore,
    ) -> Stage2ActionOutcome {
        self.actions_log.push(format!("os_update:{}", bundle.name));
        self.ab_update_outcome.take().unwrap()
    }

    fn execute_restore_factory(
        &mut self,
        os_name: &str,
        _scratch_dev: Option<&Path>,
    ) -> Stage2ActionOutcome {
        self.actions_log.push(format!("restore_factory:{os_name}"));
        self.restore_outcome.take().unwrap()
    }

    fn boot_installed_os(
        &mut self,
        meta: &OsMeta,
        _store: &mut dyn BootControlStore,
    ) -> Result<(), String> {
        self.actions_log
            .push(format!("boot_installed:{}", meta.name));
        self.boot_installed_result.clone()
    }

    fn boot_stock_mazda_connect(
        &mut self,
        _store: &mut dyn BootControlStore,
    ) -> Result<(), String> {
        self.actions_log.push("boot_stock".to_string());
        self.boot_stock_result.clone()
    }

    fn try_usb_bundle(
        &mut self,
        bundle: &UsbBundleInfo,
        _usb_dev: Option<&Path>,
    ) -> Result<(), String> {
        self.actions_log.push(format!("try_usb:{}", bundle.name));
        self.try_usb_result.clone()
    }

    fn is_media_removed(&self, _dev: &Path) -> bool {
        false
    }

    fn reboot_system(&mut self) -> Result<(), String> {
        self.rebooted = true;
        self.actions_log.push("reboot".to_string());
        Ok(())
    }
}

#[test]
fn stage2_confirm_install_runs_first_time_install_to_complete_and_restart() {
    let mut store = InMemoryBootControlStore::empty();
    let mut hw = ScriptedStage2Hw::new();
    let bundle = sample_usb_bundle("Greenlight", "2.0.0");

    // Step 1: USB plugged -> enters MainWithUsb -> select Install -> ConfirmInstall -> Rotate to Install -> OK!
    hw.push_inputs(
        vec![
            MenuInput::UsbInserted(Box::new(bundle)),
            MenuInput::RotateCw, // focus=1 ("Install Greenlight 2.0.0")
            MenuInput::OkPress,  // enters ConfirmInstall (focus=0 Cancel)
            MenuInput::RotateCw, // focus=1 ("Install Greenlight 2.0.0")
            MenuInput::OkPress,  // triggers MenuAction::InstallUsb!
        ],
        Some("/dev/sda1"),
        Some("/dev/sda1"),
    );
    // Step 2: ActionComplete(Install) auto-restarts in 3 s (or immediate OK) WITHOUT requiring
    // physical USB unplug (MZB1_ACTION_INSTALL_COMPLETE boots straight into custom OS)!
    hw.push_inputs(
        vec![MenuInput::Tick1s, MenuInput::Tick1s, MenuInput::Tick1s],
        None,
        None,
    );

    let cfg = Stage2SessionConfig::default();
    let exit = run_stage2_session(&cfg, &mut store, &mut hw).expect("session ok");
    assert_eq!(exit, Stage2ExitReason::RestartRequested);
    assert!(hw.rebooted);
    assert_eq!(hw.actions_log, vec!["first_install:Greenlight", "reboot"]);
    assert!(matches!(
        hw.screens_seen.last(),
        Some(Screen::ActionComplete {
            kind: CompleteKind::Install,
            media_removed: true,
            auto_restart_s: Some(DEFAULT_COMPLETE_AUTO_RESTART_S),
        })
    ));
}

#[test]
fn stage2_main_menu_favorites_star_toggle_ab_update_try_and_restore_factory() {
    // 1. ★ Favorites toggle persists via BootControlStore, then live USB Single-Slot Update ->
    //    Update Complete (3s auto-restart / immediate OK, no forced USB unplug) -> Restart!
    let mut store =
        InMemoryBootControlStore::with_state(sample_installed_snapshot("Greenlight", "1.0.0", 0));
    let mut hw = ScriptedStage2Hw::new();
    let update_usb = sample_usb_bundle("Greenlight", "2.1.0");
    hw.push_inputs(
        vec![
            MenuInput::RotateCw, // focus=1 (Boot Mazda Connect)
            MenuInput::Favorite, // toggles ★ default -> Stock!
            // UsbInserted preserves cursor on Boot Mazda Connect (focus=1 -> focus=3 = 1+2)!
            MenuInput::UsbInserted(Box::new(update_usb)),
            MenuInput::RotateCcw, // focus=2 (Boot Greenlight)
            MenuInput::RotateCcw, // focus=1 (Install Greenlight 2.1.0)
            MenuInput::OkPress,   // ConfirmInstall
            MenuInput::RotateCw,  // focus=1 (Install)
            MenuInput::OkPress,   // triggers single-slot OS update
        ],
        Some("/dev/sda1"),
        None,
    );
    // Immediate OK on ActionComplete(Update) restarts cleanly even while USB stays plugged in!
    hw.push_inputs(vec![MenuInput::OkPress], None, None);

    let exit = run_stage2_session(&Stage2SessionConfig::default(), &mut store, &mut hw).unwrap();
    assert_eq!(exit, Stage2ExitReason::RestartRequested);
    assert_eq!(store.saved_defaults, vec![DefaultOsChoice::Stock]);
    assert_eq!(hw.actions_log, vec!["os_update:Greenlight", "reboot"]);
    assert!(matches!(
        hw.screens_seen.last(),
        Some(Screen::ActionComplete {
            kind: CompleteKind::Update,
            media_removed: true,
            auto_restart_s: Some(DEFAULT_COMPLETE_AUTO_RESTART_S),
        })
    ));

    // 2. Try <OS> via oc_kexec_jump.ko
    let mut store_try =
        InMemoryBootControlStore::with_state(sample_installed_snapshot("Greenlight", "1.0.0", 0));
    let mut hw_try = ScriptedStage2Hw::new();
    hw_try.push_inputs(
        vec![
            MenuInput::UsbInserted(Box::new(sample_usb_bundle("DemoOS", "0.9.0"))),
            MenuInput::OkPress, // focus=0 -> Try DemoOS 0.9.0
        ],
        Some("/dev/sda1"),
        None,
    );
    let exit_try =
        run_stage2_session(&Stage2SessionConfig::default(), &mut store_try, &mut hw_try).unwrap();
    assert_eq!(
        exit_try,
        Stage2ExitReason::TriedUsb {
            os_name: "DemoOS".to_string()
        }
    );

    // 3. Restore Factory gated on 3 GB scratch media -> Restore Complete -> Restart
    let mut store_rst =
        InMemoryBootControlStore::with_state(sample_installed_snapshot("Greenlight", "1.0.0", 0));
    let mut hw_rst = ScriptedStage2Hw::new();
    hw_rst.push_inputs(
        vec![
            MenuInput::ScratchMediaChanged(Some(mzd_boot_menu::state::ScratchMedia::UsbDrive)),
            MenuInput::RotateCw,
            MenuInput::RotateCw, // focus=2 ("Restore Factory")
            MenuInput::OkPress,  // ConfirmUninstall (focus=0 Cancel)
            MenuInput::RotateCw, // focus=1 ("Restore Factory")
            MenuInput::OkPress,  // UninstallStock!
        ],
        None,
        Some("/dev/sda1"),
    );
    hw_rst.push_inputs(
        vec![
            MenuInput::OkPress, // ignored while USB still plugged!
            MenuInput::WatchedMediaRemoved,
            MenuInput::OkPress, // unlocked after pull!
        ],
        None,
        None,
    );
    let exit_rst =
        run_stage2_session(&Stage2SessionConfig::default(), &mut store_rst, &mut hw_rst).unwrap();
    assert_eq!(exit_rst, Stage2ExitReason::RestartRequested);
    assert_eq!(
        hw_rst.actions_log,
        vec!["restore_factory:Greenlight", "reboot"]
    );
    assert!(matches!(
        hw_rst.screens_seen.last(),
        Some(Screen::ActionComplete {
            kind: CompleteKind::Restore,
            ..
        })
    ));
}

#[test]
fn stage2_recovery_and_error_screens_recover_cleanly() {
    // 1. 3x failed boots automatically enter Recovery screen; OK boots Stock Mazda Connect!
    let mut store_rec =
        InMemoryBootControlStore::with_state(sample_installed_snapshot("Greenlight", "1.0.0", 3));
    let mut hw_rec = ScriptedStage2Hw::new();
    hw_rec.push_inputs(vec![MenuInput::OkPress], None, None);
    let exit_rec =
        run_stage2_session(&Stage2SessionConfig::default(), &mut store_rec, &mut hw_rec).unwrap();
    assert_eq!(exit_rec, Stage2ExitReason::BootedStock);
    assert!(matches!(hw_rec.screens_seen[0], Screen::Recovery { .. }));

    // 2. Pre-write failure shows calm Error(can_return_to_menu=true) -> OK returns to Main -> Boot Stock!
    let mut store_err =
        InMemoryBootControlStore::with_state(sample_installed_snapshot("Greenlight", "1.0.0", 0));
    let mut hw_err = ScriptedStage2Hw::new();
    hw_err.boot_installed_result = Err("corrupt OS kernel".to_string());
    hw_err.push_inputs(vec![MenuInput::OkPress], None, None); // BootInstalled fails -> Error screen
    hw_err.push_inputs(
        vec![
            MenuInput::OkPress,  // Error(can_return_to_menu=true) -> returns to Main!
            MenuInput::RotateCw, // focus=1 Boot Mazda Connect
            MenuInput::OkPress,  // BootStock succeeds!
        ],
        None,
        None,
    );
    let exit_err =
        run_stage2_session(&Stage2SessionConfig::default(), &mut store_err, &mut hw_err).unwrap();
    assert_eq!(exit_err, Stage2ExitReason::BootedStock);
    assert!(matches!(
        hw_err.screens_seen[1],
        Screen::Error {
            can_return_to_menu: true,
            ..
        }
    ));
}

#[test]
fn stage2_mzb1_empty_store_and_carrier_arg_contracts() {
    // 1. Mzb1BootControlStore empty load & one-shot next-action consumption
    let tmp = TempDir::new("mzb1-empty-store");
    let mut empty_store = Mzb1BootControlStore::new(tmp.path(), None, None, true, false);
    assert!(empty_store.load().unwrap().is_none());
    assert!(empty_store.save_default_os(DefaultOsChoice::Stock).is_err());

    fs::create_dir_all(tmp.path().join("mzd-boot")).unwrap();
    let na_path = empty_store.next_action_path();
    fs::write(&na_path, "confirm-restore\n").unwrap();
    assert_eq!(
        empty_store.consume_next_action(),
        Some(Stage2BootIntent::ConfirmRestore)
    );
    assert!(
        !na_path.exists(),
        "next-action must be unlinked immediately"
    );
    assert_eq!(empty_store.consume_next_action(), None);

    // 2. Helper contracts (Two-Stage p4-only; legacy 3-part p3-as-OS-data is retired!)
    assert_eq!(select_stage2_os_data_dev(true), Some("/dev/mmcblk0p4"));
    assert_eq!(select_stage2_os_data_dev(false), None);

    let try_args = build_stage2_try_usb_args(Path::new("/run/mzd-boot/usb"), None);
    assert_eq!(try_args[0], "boot");
    assert!(try_args.contains(&"mzd_boot.live_usb=1".to_string()));
    assert!(try_args.contains(&"--no-bootloop-track".to_string()));
    assert!(!try_args.contains(&"--kexec-module".to_string()));

    let boot_args =
        build_stage2_boot_installed_args(Path::new("/tmp/mzd-data/mzd-boot/os/boot"), None);
    assert_eq!(boot_args[0], "boot");
    assert!(boot_args.contains(&"--no-bootloop-track".to_string()));
    assert!(!boot_args.contains(&"--kexec-module".to_string()));

    let stock_file_args = build_stage2_boot_stock_args(
        Path::new("/tmp/p3/mzd-boot/factory/stock-zimage"),
        Path::new("/tmp/p3/mzd-boot/factory/stock-initrd"),
        Path::new("/lib/mzd-boot/oc_kexec_jump.ko"),
        StockCmdlineSource::File(Path::new("/tmp/p3/mzd-boot/factory/stock-cmdline")),
    );
    assert_eq!(stock_file_args[0], "kexec-stock");
    assert!(stock_file_args.contains(&"--via-kexec-module".to_string()));
    assert!(stock_file_args.contains(&"--cmdline-file".to_string()));

    let sanitized = sanitize_stock_cmdline_fallback(
        "console=ttymxc1,115200 video=mxcfb0:dev=ldb,LDB-WVGA rdinit=/mzd-boot usbcore.authorized_default=1 mzd_boot.stock_pid1=1 mzd.bench=1 gl_fh.x=1 dmfc=3",
    )
    .expect("sanitized fallback cmdline");
    assert_eq!(
        sanitized,
        "console=ttymxc1,115200 video=mxcfb0:dev=ldb,LDB-WVGA dmfc=3"
    );
    assert_eq!(
        sanitize_stock_cmdline_fallback("rdinit=/mzd-boot mzd.bench=1"),
        None
    );

    let stock_inline_args = build_stage2_boot_stock_args(
        Path::new("/tmp/p3/mzd-boot/factory/stock-zimage"),
        Path::new("/tmp/p3/mzd-boot/factory/stock-initrd"),
        Path::new("/lib/mzd-boot/oc_kexec_jump.ko"),
        StockCmdlineSource::Inline(&sanitized),
    );
    assert!(stock_inline_args.contains(&"--cmdline".to_string()));
    assert!(stock_inline_args.contains(&sanitized));

    // P1-4: root-level `rootfs.tar` alongside `boot/cmu-boot.toml` resolves cleanly!
    let usb_tmp = TempDir::new("ab-root-tar");
    let usb_boot = usb_tmp.path().join("boot");
    fs::create_dir_all(&usb_boot).unwrap();
    let root_tar = usb_tmp.path().join("rootfs.tar");
    fs::write(&root_tar, b"tar-bytes").unwrap();
    let mut usb_bundle = sample_usb_bundle("Greenlight", "2.2.0");
    usb_bundle.bundle_dir = usb_boot.clone();
    match resolve_bundle_rootfs_source(&usb_boot, &usb_bundle, None)
        .expect("resolve root-level rootfs.tar from boot/ bundle_dir")
    {
        crate::path_a::RootfsSource::TarFile { path, .. } => assert_eq!(path, root_tar),
        other => panic!("expected root-level TarFile, got {other:?}"),
    }
}

#[test]
fn stage2_action_env_and_stock_launched_confirm_install_cancel() {
    // PID-1 action.env parser accepts GL_FH_ACTION=stage2-menu & options
    let parsed = crate::pid1_helper::parse_action_env(
        "GL_FH_ACTION=stage2-menu\nGL_FH_INITIAL_SCREEN=confirm-install\nGL_FH_CARRIER_BIN=/bin/mzd-carrier\nGL_FH_KEXEC_MODULE=/lib/mzd-boot/oc_kexec_jump.ko\nGL_FH_BENCH_STDIN=1\n",
    )
    .expect("parse stage2-menu action.env");
    assert!(crate::pid1_helper::needs_mmc_modules(&parsed));
    assert!(crate::pid1_helper::requires_vip_keepalive(&parsed));
    match parsed {
        crate::pid1_helper::FlashHelperConfig::Stage2Menu {
            initial_screen,
            carrier_bin_path,
            kexec_module_path,
            bench_stdin,
            cancel_exits_to_stock,
            ..
        } => {
            assert_eq!(initial_screen, Stage2InitialScreen::ConfirmInstall);
            assert_eq!(carrier_bin_path, Some(PathBuf::from("/bin/mzd-carrier")));
            assert_eq!(
                kexec_module_path,
                Some(PathBuf::from("/lib/mzd-boot/oc_kexec_jump.ko"))
            );
            assert!(bench_stdin);
            assert!(cancel_exits_to_stock);
        }
        other => panic!("unexpected parsed variant: {other:?}"),
    }

    // Explicit GL_FH_CANCEL_EXITS_TO_STOCK=0 overrides confirm-install default, and wdog-reset
    // CLI args match mzd-carrier's confirmed warm-reset contract.
    let parsed_override = crate::pid1_helper::parse_action_env(
        "GL_FH_ACTION=stage2-menu\nGL_FH_INITIAL_SCREEN=confirm-install\nGL_FH_CANCEL_EXITS_TO_STOCK=0\n",
    )
    .expect("parse stage2-menu with explicit cancel_exits_to_stock=0");
    match parsed_override {
        crate::pid1_helper::FlashHelperConfig::Stage2Menu {
            cancel_exits_to_stock,
            ..
        } => assert!(!cancel_exits_to_stock),
        other => panic!("unexpected parsed variant: {other:?}"),
    }
    assert_eq!(
        build_stage2_wdog_reset_args(),
        vec![
            "wdog-reset".to_string(),
            "--confirm-wdog1-warm-reset".to_string()
        ]
    );

    // Already-installed car launched from Stock Mazda Connect (`cancel_exits_to_stock = true`)
    // with `--initial-screen confirm-install`: pressing Exit/Cancel returns to Mazda Connect!
    let mut installed_store =
        InMemoryBootControlStore::with_state(sample_installed_snapshot("Greenlight", "2.0.0", 0));
    let mut hw_cancel_stock = ScriptedStage2Hw::new();
    let usb_bundle_for_cancel = sample_usb_bundle("Greenlight", "2.1.0");
    hw_cancel_stock
        .steps
        .push_back(Box::new(move |state, _store| {
            // Simulate bounded USB settle before first paint on ConfirmInstall
            state.usb = Some(usb_bundle_for_cancel.clone());
            state.apply_initial_screen(InitialScreen::ConfirmInstall);
            assert_eq!(
                state.screen,
                Screen::ConfirmInstall {
                    focus: 0,
                    return_to: mzd_boot_menu::state::ReturnScreen::ExitToCaller,
                }
            );
            let act = state.handle_input(MenuInput::OkPress); // focus 0 = Exit
            Stage2MenuRunResult {
                action: act,
                usb_dev: Some(PathBuf::from("/dev/sdb1")),
                scratch_dev: None,
                recovered_stock_toob: None,
                last_battery_mv: None,
            }
        }));
    let cfg_stock_cancel = Stage2SessionConfig {
        initial_screen: Stage2InitialScreen::ConfirmInstall,
        cancel_exits_to_stock: true,
        ..Stage2SessionConfig::default()
    };
    let exit_reason = run_stage2_session(
        &cfg_stock_cancel,
        &mut installed_store,
        &mut hw_cancel_stock,
    )
    .expect("stock-launched ConfirmInstall Cancel on installed car");
    assert_eq!(exit_reason, Stage2ExitReason::BootedStock);
    assert_eq!(hw_cancel_stock.actions_log, vec!["boot_stock"]);
}

#[test]
fn mzb1_boot_control_store_alternates_boot1_sectors_and_bridges_stage1_intents() {
    let tmp = TempDir::new("mzb1-store");
    let data_root = tmp.path().join("p4");
    fs::create_dir_all(&data_root).unwrap();
    let boot1 = tmp.path().join("boot1.img");
    fs::write(&boot1, vec![0u8; 4 * 1024 * 1024]).unwrap();

    // Seed immutable p4:/mzd-boot/os/meta.toml + MZB1 v2 on boot1
    let meta = OsMeta {
        id: Some("greenlight".to_string()),
        name: "Greenlight".to_string(),
        version: Some("2.3.0".to_string()),
        rootfs_tar_sha256: Some("b".repeat(64)),
        mzd_boot_version: Some("2.0.0".to_string()),
    };
    save_os_meta_atomic(&data_root.join(OS_META_REL_PATH), &meta).unwrap();

    let mut store = Mzb1BootControlStore::new(&data_root, Some(boot1.clone()), None, true, false);
    assert!(!store.has_valid_mzb1());

    let mzb_init = Mzb1ControlBlock {
        seq: 1,
        trial_pending: false,
        default_os: DefaultOs::Custom,
        next_action: Mzb1NextAction::BootMenu,
        boot_attempts: 0,
        max_attempts: 3,
        stage2_part_num: 3,
        os_part_num: 4,
        p3_start_lba: 2_500_000,
        p3_sectors: 32_768,
        p4_start_lba: 2_532_768,
        p4_sectors: 4_000_000,
        ..Mzb1ControlBlock::default()
    };
    store
        .write_mzb1_block(&mzb_init)
        .expect("write initial MZB1 v2");
    assert!(store.has_valid_mzb1());

    // ★ toggle persists atomically to opposite boot1 sector!
    store
        .save_default_os(DefaultOsChoice::Stock)
        .expect("save ★ default Stock");
    let arb = store.read_mzb1().unwrap().unwrap();
    assert_eq!(arb.block.default_os, DefaultOs::Stock);
    assert_eq!(arb.block.seq, 2);
    assert_eq!(store.load().unwrap().unwrap().default_os, DefaultOs::Stock);

    // When both MZB1=BootMenu and p4/mzd-boot/next-action=confirm-install exist,
    // consume_next_action returns ConfirmInstall AND clears both!
    fs::create_dir_all(data_root.join("mzd-boot")).unwrap();
    fs::write(data_root.join(NEXT_ACTION_REL_PATH), "confirm-install\n").unwrap();
    assert_eq!(
        store.consume_next_action(),
        Some(Stage2BootIntent::ConfirmInstall)
    );
    assert!(!data_root.join(NEXT_ACTION_REL_PATH).exists());
    assert_eq!(
        store.read_mzb1().unwrap().unwrap().block.next_action,
        Mzb1NextAction::None
    );

    // prepare_stage1_boot_custom clears boot_attempts=0, preserves trial_pending, & sets BootCustomOnce
    let mzb_trial = Mzb1ControlBlock {
        trial_pending: true,
        boot_attempts: 2,
        max_attempts: 3,
        next_action: Mzb1NextAction::BootMenu,
        ..store.read_mzb1().unwrap().unwrap().block
    };
    store
        .write_mzb1_block(&mzb_trial)
        .expect("write unsettled trial MZB1 v2");
    let loaded_trial = store.load().unwrap().unwrap();
    assert!(loaded_trial.trial_pending);
    assert_eq!(loaded_trial.boot_attempts, 2);

    assert!(store.prepare_stage1_boot_custom().unwrap());
    let arb_keep_trial = store.read_mzb1().unwrap().unwrap();
    assert!(arb_keep_trial.block.trial_pending);
    assert_eq!(arb_keep_trial.block.boot_attempts, 0);
    assert_eq!(
        arb_keep_trial.block.next_action,
        Mzb1NextAction::BootCustomOnce
    );

    // prepare_stage1_boot_stock sets BootStock
    assert!(store.prepare_stage1_boot_stock().unwrap());
    assert_eq!(
        store.read_mzb1().unwrap().unwrap().block.next_action,
        Mzb1NextAction::BootStock
    );

    // parse_stage1_cmdline_rc detects strike exhaustion (rc=2) and OS load error (rc=3)
    assert_eq!(
        parse_stage1_cmdline_rc("console=ttymxc1,115200 mzd_boot.stage1_rc=2"),
        Some(2)
    );
    assert!(cmdline_indicates_stage1_recovery(
        "rdinit=/mzd-boot mzd_boot.stage1_ver=2.0.0 mzd_boot.stage1_rc=2"
    ));
    assert!(cmdline_indicates_stage1_recovery(
        "rdinit=/mzd-boot mzd_boot.stage1_ver=2.0.0 mzd_boot.stage1_rc=3"
    ));
    assert!(!cmdline_indicates_stage1_recovery(
        "rdinit=/mzd-boot mzd_boot.stage1_rc=0"
    ));
}

#[test]
fn stage2_upfront_storage_classifier_refuses_unsupported_before_install_and_zero_store_writes() {
    use mzd_boot_layout::classifier::UnsupportedReason;

    let mut store = InMemoryBootControlStore::empty();
    store.next_action = Some(Stage2BootIntent::ConfirmInstall);
    let mut hw = ScriptedStage2Hw::new();
    hw.storage_state = CmuStorageState::UnsupportedStorage(UnsupportedReason::Boot1UnknownData {
        first4: [0xDE, 0xAD, 0xBE, 0xEF],
    });
    // Pressing OK on the calm UnsupportedStorage refusal screen exits cleanly -> reboot!
    hw.push_inputs(vec![MenuInput::OkPress], None, None);

    let cfg = Stage2SessionConfig {
        initial_screen: Stage2InitialScreen::ConfirmInstall,
        ..Stage2SessionConfig::default()
    };
    let exit = run_stage2_session(&cfg, &mut store, &mut hw).expect("refusal exit ok");
    assert_eq!(
        exit,
        Stage2ExitReason::UnsupportedStorageRefused { code: "CMU-B1-01" }
    );
    assert!(hw.rebooted);
    assert_eq!(hw.actions_log, vec!["reboot"]);
    // Zero mutations to BootControlStore (next_action was NOT even consumed!).
    assert_eq!(store.next_action, Some(Stage2BootIntent::ConfirmInstall));
    assert_eq!(
        hw.screens_seen,
        vec![Screen::Error {
            kind: ErrorScreenKind::UnsupportedStorage { code: "CMU-B1-01" },
            can_return_to_menu: false,
        }]
    );

    // Legacy 3-partition Split-TOOB layout MUST ALSO be refused upfront with calm CMU-LEG-01!
    let mut legacy_store = InMemoryBootControlStore::empty();
    legacy_store.next_action = Some(Stage2BootIntent::ConfirmInstall);
    let mut legacy_hw = ScriptedStage2Hw::new();
    legacy_hw.storage_state = CmuStorageState::LegacyThreePartInstalled;
    legacy_hw.push_inputs(vec![MenuInput::OkPress], None, None);
    let legacy_exit = run_stage2_session(&cfg, &mut legacy_store, &mut legacy_hw)
        .expect("legacy 3-part refusal ok");
    assert_eq!(
        legacy_exit,
        Stage2ExitReason::UnsupportedStorageRefused { code: "CMU-LEG-01" }
    );
    assert!(legacy_hw.rebooted);
    assert_eq!(legacy_hw.actions_log, vec!["reboot"]);
    assert_eq!(
        legacy_store.next_action,
        Some(Stage2BootIntent::ConfirmInstall)
    );
    assert_eq!(
        legacy_hw.screens_seen,
        vec![Screen::Error {
            kind: ErrorScreenKind::UnsupportedStorage { code: "CMU-LEG-01" },
            can_return_to_menu: false,
        }]
    );
}

#[test]
fn stage2_low_battery_guard_refuses_below_11v_and_allows_at_or_above_11v() {
    assert_eq!(check_stage2_battery_mv(Some(10_999)), Err(10_999));
    assert_eq!(check_stage2_battery_mv(Some(11_000)), Ok(()));
    assert_eq!(check_stage2_battery_mv(Some(14_200)), Ok(()));
    assert_eq!(check_stage2_battery_mv(None), Ok(()));

    // 1. First-time Install with 10,800 mV refuses BEFORE execute_first_time_install!
    let mut store = InMemoryBootControlStore::empty();
    let mut hw = ScriptedStage2Hw::new();
    let bundle = sample_usb_bundle("Greenlight", "2.0.0");
    hw.push_inputs_with_battery(
        vec![
            MenuInput::UsbInserted(Box::new(bundle)),
            MenuInput::RotateCw,
            MenuInput::OkPress,
            MenuInput::RotateCw,
            MenuInput::OkPress,
        ],
        Some("/dev/sda1"),
        Some("/dev/sda1"),
        Some(10_800),
    );
    hw.push_inputs(vec![MenuInput::OkPress], None, None); // Restart from LowBatteryPreWrite
    let exit = run_stage2_session(&Stage2SessionConfig::default(), &mut store, &mut hw)
        .expect("low battery session");
    assert_eq!(exit, Stage2ExitReason::RestartRequested);
    assert_eq!(hw.actions_log, vec!["reboot"]); // execute_first_time_install NEVER ran!
    assert_eq!(
        hw.screens_seen.last(),
        Some(&Screen::Error {
            kind: ErrorScreenKind::LowBatteryPreWrite,
            can_return_to_menu: false,
        })
    );

    // 2. Installed car Restore Factory with 10,999 mV refuses -> Back to Menu -> Boot Stock!
    let mut store_rst =
        InMemoryBootControlStore::with_state(sample_installed_snapshot("Greenlight", "2.0.0", 0));
    let mut hw_rst = ScriptedStage2Hw::new();
    hw_rst.push_inputs_with_battery(
        vec![
            MenuInput::ScratchMediaChanged(Some(mzd_boot_menu::state::ScratchMedia::UsbDrive)),
            MenuInput::RotateCw,
            MenuInput::RotateCw,
            MenuInput::OkPress,
            MenuInput::RotateCw,
            MenuInput::OkPress,
        ],
        None,
        Some("/dev/sda1"),
        Some(10_999),
    );
    hw_rst.push_inputs(
        vec![
            MenuInput::OkPress,  // Back to Menu (can_return_to_menu = true!)
            MenuInput::RotateCw, // focus=1 Boot Mazda Connect
            MenuInput::OkPress,
        ],
        None,
        None,
    );
    let exit_rst = run_stage2_session(&Stage2SessionConfig::default(), &mut store_rst, &mut hw_rst)
        .expect("low battery restore refusal");
    assert_eq!(exit_rst, Stage2ExitReason::BootedStock);
    assert_eq!(hw_rst.actions_log, vec!["boot_stock"]);
    assert_eq!(
        hw_rst.screens_seen[1],
        Screen::Error {
            kind: ErrorScreenKind::LowBatteryPreWrite,
            can_return_to_menu: true,
        }
    );
}

#[test]
fn probe_cmu_storage_from_paths_classifies_real_files_bone_stock_two_stage_and_dirty_boot1() {
    use mzd_boot_layout::two_stage_mbr::{patch_two_stage_mbr_sector, plan_two_stage_install};
    use mzd_boot_layout::{
        FactoryMbrLayout, HARDWARE_EMMC_TOTAL_SECTORS, MBR_ENTRY_SIZE, MBR_SIG_OFFSET,
        MBR_SIGNATURE, MBR_TABLE_OFFSET, RegionProfile, ShrinkPolicy,
    };

    let tmp = TempDir::new("storage-probe");
    let emmc = tmp.path().join("emmc.img");
    let boot1 = tmp.path().join("boot1.img");
    let ffx00 = tmp.path().join("ffx00.img");

    // Factory MBR
    let factory = FactoryMbrLayout::hardware_factory();
    let mut mbr = [0u8; 512];
    for (idx, part) in [factory.p1, factory.p2].iter().enumerate() {
        let off = MBR_TABLE_OFFSET + idx * MBR_ENTRY_SIZE;
        mbr[off + 4] = part.partition_type;
        mbr[off + 8..off + 12].copy_from_slice(&(part.start_sector as u32).to_le_bytes());
        mbr[off + 12..off + 16].copy_from_slice(&(part.sector_count as u32).to_le_bytes());
    }
    mbr[MBR_SIG_OFFSET..512].copy_from_slice(&MBR_SIGNATURE);
    fs::write(&emmc, mbr).unwrap();

    // Clean blank boot1 (1 MiB all 0x00)
    fs::write(&boot1, vec![0u8; 1024 * 1024]).unwrap();

    // Factory Stock /dev/ffx00 image (44,744 sectors)
    let mut ffx = vec![0xfeu8; crate::FFX00_TOTAL_BYTES as usize];
    ffx[0..4].copy_from_slice(&0x424f_4f54u32.to_le_bytes());
    ffx[4..8].copy_from_slice(&3u32.to_le_bytes());
    for (idx, (k, pbytes, start, nsec)) in [
        (0u32, 2_404_776u32, 1u32, 4_697u32),
        (2u32, 125u32, 4_698u32, 1u32),
        (1u32, 1_579_277u32, 4_699u32, 3_085u32),
    ]
    .iter()
    .enumerate()
    {
        let off = 0x40 + idx * 20;
        ffx[off..off + 4].copy_from_slice(&k.to_le_bytes());
        ffx[off + 4..off + 8].copy_from_slice(&20u32.to_le_bytes());
        ffx[off + 8..off + 12].copy_from_slice(&pbytes.to_le_bytes());
        ffx[off + 12..off + 16].copy_from_slice(&start.to_le_bytes());
        ffx[off + 16..off + 20].copy_from_slice(&nsec.to_le_bytes());
    }
    fs::write(&ffx00, &ffx).unwrap();

    assert_eq!(
        probe_cmu_storage_from_paths(
            &emmc,
            HARDWARE_EMMC_TOTAL_SECTORS,
            Some(&boot1),
            &ffx00,
            true,
            false,
        ),
        CmuStorageState::BoneStockClean
    );

    // Out-of-range /dev/ffx00 geometry (e.g. 1 MiB = 2,048 sectors < 8 MiB floor) MUST
    // preserve exact CMU-FFX-02 (Ffx00Geometry) rather than masking as CMU-FFX-01!
    let tiny_ffx = tmp.path().join("ffx00-tiny.img");
    fs::write(&tiny_ffx, &ffx[..1024 * 1024]).unwrap();
    match probe_cmu_storage_from_paths(
        &emmc,
        HARDWARE_EMMC_TOTAL_SECTORS,
        Some(&boot1),
        &tiny_ffx,
        true,
        false,
    ) {
        CmuStorageState::UnsupportedStorage(r) => assert_eq!(r.code(), "CMU-FFX-02"),
        other => panic!("expected CMU-FFX-02 on 1 MiB ffx00, got {other:?}"),
    }

    // Dirty unknown byte on boot1 -> refused with CMU-B1-01
    let mut dirty_b1 = vec![0u8; 1024 * 1024];
    dirty_b1[0..4].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    fs::write(&boot1, &dirty_b1).unwrap();
    match probe_cmu_storage_from_paths(
        &emmc,
        HARDWARE_EMMC_TOTAL_SECTORS,
        Some(&boot1),
        &ffx00,
        true,
        false,
    ) {
        CmuStorageState::UnsupportedStorage(r) => assert_eq!(r.code(), "CMU-B1-01"),
        other => panic!("expected CMU-B1-01 on dirty boot1, got {other:?}"),
    }

    // TwoStageInstalled (4-part MBR + valid MZB1 + Stage 1 2-entry TOOB)
    let policy = ShrinkPolicy::default();
    let plan = plan_two_stage_install(
        &factory,
        RegionProfile::Na.typical_resources_used_bytes(),
        &policy,
    )
    .unwrap();
    let ts_mbr = patch_two_stage_mbr_sector(&mbr, &plan, &policy).unwrap();
    fs::write(&emmc, ts_mbr).unwrap();
    fs::write(&boot1, vec![0u8; 1024 * 1024]).unwrap();
    write_mzb1_atomic_to_boot1(
        &boot1,
        &Mzb1ControlBlock {
            seq: 1,
            p3_start_lba: plan.installed.p3.start_sector,
            p3_sectors: plan.installed.p3.sector_count,
            p4_start_lba: plan.installed.p4.start_sector,
            p4_sectors: plan.installed.p4.sector_count,
            ..Mzb1ControlBlock::default()
        },
        true,
    )
    .unwrap();
    let s1_s0 = crate::build_option_a2_toob_sector(78_548, 154, 23).unwrap();
    ffx[..512].copy_from_slice(&s1_s0);
    fs::write(&ffx00, &ffx).unwrap();

    assert_eq!(
        probe_cmu_storage_from_paths(
            &emmc,
            HARDWARE_EMMC_TOTAL_SECTORS,
            Some(&boot1),
            &ffx00,
            true,
            false,
        ),
        CmuStorageState::TwoStageInstalled
    );
}

#[test]
fn stage2_menu_populates_installed_id_sha_and_resolves_upgrade_progress() {
    let sha_old = format!("fe329cde{}", "0".repeat(56));
    let sha_new = format!("aab38211{}", "1".repeat(56));

    let installed = OsMeta {
        id: Some("greenlight".to_string()),
        name: "Greenlight".to_string(),
        version: Some("2.0.0".to_string()),
        rootfs_tar_sha256: Some(sha_old.clone()),
        mzd_boot_version: Some("2.0.0".to_string()),
    };

    // 1. build_initial_menu_state & refresh_menu_state_from_store carry installed_id + rootfs_tar_sha256
    let mut snap = sample_installed_snapshot("Greenlight", "2.0.0", 0);
    snap.os_meta = Some(installed.clone());
    let mut store = InMemoryBootControlStore::with_state(snap);
    let cfg = Stage2SessionConfig::default();
    let mut state = build_initial_menu_state(&store, &cfg);
    assert_eq!(state.installed_id.as_deref(), Some("greenlight"));
    assert_eq!(
        state.installed_rootfs_sha256.as_deref(),
        Some(sha_old.as_str())
    );

    let upgraded = OsMeta {
        rootfs_tar_sha256: Some(sha_new.clone()),
        ..installed.clone()
    };
    store.state.as_mut().unwrap().os_meta = Some(upgraded);
    refresh_menu_state_from_store(&mut state, &store);
    assert_eq!(state.installed_id.as_deref(), Some("greenlight"));
    assert_eq!(
        state.installed_rootfs_sha256.as_deref(),
        Some(sha_new.as_str())
    );

    // 2. resolve_os_update_progress covers all 4 cases
    let mut usb_dev = sample_usb_bundle("Greenlight", "2.0.0");
    usb_dev.id = Some("greenlight".to_string());
    usb_dev.rootfs_tar_sha256 = Some(sha_new.clone());

    // No installed meta (legacy v1) -> Installing, no transition
    assert_eq!(
        resolve_os_update_progress(None, &usb_dev),
        (FbProgressKind::Installing, None)
    );
    // Same-OS non-release dev upgrade -> Upgrading + (fe329cde, aab38211)
    assert_eq!(
        resolve_os_update_progress(Some(&installed), &usb_dev),
        (
            FbProgressKind::Upgrading,
            Some(("fe329cde".to_string(), "aab38211".to_string()))
        )
    );
    // Same-OS release upgrade (2.0.0 -> 2.1.0) -> Upgrading, no SHA transition
    let mut usb_rel = usb_dev.clone();
    usb_rel.version = Some("2.1.0".to_string());
    assert_eq!(
        resolve_os_update_progress(Some(&installed), &usb_rel),
        (FbProgressKind::Upgrading, None)
    );
    // Different OS swap (Greenlight -> OtherOS) -> Installing, no SHA transition
    let mut usb_other = sample_usb_bundle("OtherOS", "1.0.0");
    usb_other.id = Some("otheros".to_string());
    usb_other.rootfs_tar_sha256 = Some(sha_new);
    assert_eq!(
        resolve_os_update_progress(Some(&installed), &usb_other),
        (FbProgressKind::Installing, None)
    );

    // 3. update_phase_label swaps InstallingOs -> "Upgrading" strictly on FbProgressKind::Upgrading
    assert_eq!(
        update_phase_label(FbProgressKind::Upgrading, PathAProgressPhase::InstallingOs),
        "Upgrading"
    );
    assert_eq!(
        update_phase_label(FbProgressKind::Installing, PathAProgressPhase::InstallingOs),
        "Installing"
    );
    assert_eq!(
        update_phase_label(FbProgressKind::Upgrading, PathAProgressPhase::Verifying),
        "Verifying"
    );
}

#[test]
fn stage2_os_swap_uses_install_complete_not_update_complete() {
    let mut store =
        InMemoryBootControlStore::with_state(sample_installed_snapshot("Greenlight", "2.0.0", 0));
    let mut hw = ScriptedStage2Hw::new();
    let mut other_usb = sample_usb_bundle("OtherOS", "1.0.0");
    other_usb.id = Some("otheros".to_string());
    hw.push_inputs(
        vec![
            MenuInput::UsbInserted(Box::new(other_usb)),
            MenuInput::RotateCw, // focus=1 (Install OtherOS 1.0.0)
            MenuInput::OkPress,  // ConfirmInstall (Install button)
            MenuInput::RotateCw, // focus=1 (Install)
            MenuInput::OkPress,  // triggers single-slot OS swap
        ],
        Some("/dev/sda1"),
        None,
    );
    hw.push_inputs(vec![MenuInput::OkPress], None, None);

    let exit = run_stage2_session(&Stage2SessionConfig::default(), &mut store, &mut hw).unwrap();
    assert_eq!(exit, Stage2ExitReason::RestartRequested);
    assert_eq!(hw.actions_log, vec!["os_update:OtherOS", "reboot"]);
    assert!(matches!(
        hw.screens_seen.last(),
        Some(Screen::ActionComplete {
            kind: CompleteKind::Install,
            media_removed: true,
            auto_restart_s: Some(DEFAULT_COMPLETE_AUTO_RESTART_S),
        })
    ));
}
