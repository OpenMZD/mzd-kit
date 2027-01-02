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
    MenuAction, MenuInput, MenuState, Screen, USB_MUTATION_PRESS_INHIBIT, UsbBundleInfo,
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
        ffx00_is_factory_stock: false,
    }
}

fn sample_usb_bundle(name: &str, ver: &str) -> UsbBundleInfo {
    UsbBundleInfo {
        bundle_path: PathBuf::from("/run/mzd-boot/usb/greenlight.mzd"),
        id: Some("greenlight".to_string()),
        name: name.to_string(),
        version: Some(ver.to_string()),
        kernel_sha256: "b".repeat(64),
        dtb_sha256: "c".repeat(64),
        initramfs_sha256: Some("e".repeat(64)),
        two_stage: None,
        cmdline: Some("console=ttymxc1,115200".to_string()),
        bundled_mzd_boot_sha256: None,
        bundled_mzd_boot_version: None,
        install_tips: Vec::new(),
        rootfs_install_error: None,
    }
}

struct InMemoryBootControlStore {
    state: Option<Stage2BootSnapshot>,
    next_action: Option<Stage2BootIntent>,
    has_mzb1: bool,
    fail_save_default: bool,
    saved_defaults: Vec<DefaultOsChoice>,
}

impl InMemoryBootControlStore {
    fn empty() -> Self {
        Self {
            state: None,
            next_action: None,
            has_mzb1: false,
            fail_save_default: false,
            saved_defaults: Vec::new(),
        }
    }

    fn with_state(st: Stage2BootSnapshot) -> Self {
        let has_mzb1 = st.os_meta.is_some();
        Self {
            state: Some(st),
            next_action: None,
            has_mzb1,
            fail_save_default: false,
            saved_defaults: Vec::new(),
        }
    }
}

impl BootControlStore for InMemoryBootControlStore {
    fn load(&self) -> Result<Option<Stage2BootSnapshot>, String> {
        Ok(self.state.clone())
    }

    fn has_valid_mzb1(&self) -> bool {
        self.has_mzb1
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

type StagedPrepareResult = Result<UsbBundleInfo, (&'static str, String)>;
type ResumedUsbPrepareResult = Result<(UsbBundleInfo, PathBuf), (&'static str, String)>;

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
    errors_recorded: Vec<(&'static str, String)>,
    pending_resume: Option<crate::pid1_helper::ReexecResumePlan>,
    staged_bundle_result: Option<StagedPrepareResult>,
    resumed_usb_result: Option<ResumedUsbPrepareResult>,
    reexec_requests_seen: Vec<(
        crate::pid1_helper::ReexecResumeSource,
        crate::pid1_helper::ReexecResumeAction,
    )>,
    reexec_error: Option<SelfReexecError>,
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
            restore_outcome: Some(Stage2ActionOutcome::Succeeded { watched_dev: None }),
            try_usb_result: Ok(()),
            boot_installed_result: Ok(()),
            boot_stock_result: Ok(()),
            rebooted: false,
            actions_log: Vec::new(),
            errors_recorded: Vec::new(),
            pending_resume: None,
            staged_bundle_result: None,
            resumed_usb_result: None,
            reexec_requests_seen: Vec::new(),
            reexec_error: None,
        }
    }

    fn push_inputs(&mut self, inputs: Vec<MenuInput>, usb_dev: Option<&str>) {
        self.push_inputs_with_battery(inputs, usb_dev, None);
    }

    fn push_inputs_with_battery(
        &mut self,
        inputs: Vec<MenuInput>,
        usb_dev: Option<&str>,
        last_battery_mv: Option<u16>,
    ) {
        let usb_dev = usb_dev.map(PathBuf::from);
        self.steps.push_back(Box::new(move |state, store| {
            let mut now = std::time::Instant::now();
            for ev in &inputs {
                let prev = state.default_os;
                let act = state.handle_input_at(ev.clone(), now);
                if matches!(ev, MenuInput::UsbInserted(_) | MenuInput::UsbRemoved) {
                    // Advance synthetic clock past the 400 ms post-USB-mutation press-inhibit
                    // window so scripted functional flow tests model deliberate post-enumeration
                    // user presses cleanly.
                    now += USB_MUTATION_PRESS_INHIBIT;
                }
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
                        last_battery_mv,
                    };
                }
            }
            Stage2MenuRunResult {
                action: MenuAction::Preempted,
                usb_dev: None,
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
        self.screens_seen.push(state.screen.clone());
        let mut step = self.steps.pop_front().ok_or("no scripted step remaining")?;
        Ok(step(state, store))
    }

    fn execute_first_time_install(
        &mut self,
        bundle: &UsbBundleInfo,
        _usb_dev: Option<&Path>,
    ) -> Stage2ActionOutcome {
        self.actions_log
            .push(format!("first_install:{}", bundle.name));
        self.first_install_outcome.take().unwrap()
    }

    fn execute_os_update(
        &mut self,
        bundle: &UsbBundleInfo,
        _usb_dev: Option<&Path>,
        source: OsUpdateSource,
        _store: &mut dyn BootControlStore,
    ) -> Stage2ActionOutcome {
        let src_tag = match source {
            OsUpdateSource::Usb => "os_update",
            OsUpdateSource::Staged => "staged_update",
        };
        self.actions_log.push(format!("{src_tag}:{}", bundle.name));
        self.ab_update_outcome.take().unwrap()
    }

    fn execute_restore_factory(
        &mut self,
        os_name: &str,
        _usb_dev: Option<&Path>,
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

    fn on_stage2_error(&mut self, code: &'static str, detail: &str, _store: &dyn BootControlStore) {
        self.errors_recorded.push((code, detail.to_string()));
    }

    fn take_reexec_resume(&mut self) -> Option<crate::pid1_helper::ReexecResumePlan> {
        self.pending_resume.take()
    }

    fn maybe_reexec_from_bundle(
        &mut self,
        req: &SelfReexecRequest<'_>,
    ) -> Result<(), SelfReexecError> {
        self.reexec_requests_seen.push((req.source, req.action));
        if let Some(err) = self.reexec_error.take() {
            return Err(err);
        }
        Ok(())
    }

    fn prepare_staged_update_bundle(&mut self) -> Result<UsbBundleInfo, (&'static str, String)> {
        self.staged_bundle_result.take().unwrap_or_else(|| {
            Err((
                error_report::ERR_UPD_STAGED_MISSING,
                "staged-update bundle not configured".to_string(),
            ))
        })
    }

    fn prepare_resumed_usb_bundle(
        &mut self,
        _plan: &crate::pid1_helper::ReexecResumePlan,
    ) -> Result<(UsbBundleInfo, PathBuf), (&'static str, String)> {
        self.resumed_usb_result.take().unwrap_or_else(|| {
            Err((
                error_report::ERR_UPD_RESUME,
                "resumed USB bundle not configured".to_string(),
            ))
        })
    }
}

#[test]
fn stage2_confirm_install_runs_first_time_install_to_complete_and_restart() {
    let mut store = InMemoryBootControlStore::empty();
    let mut hw = ScriptedStage2Hw::new();
    let bundle = sample_usb_bundle("Greenlight", "2.0.0");

    // Step 1: USB plugged -> enters MainWithUsb (0=BootInstalled, 1=BootStock, 2=Try, 3=Install)
    //         -> select Install -> ConfirmInstall -> Rotate to Install -> OK!
    hw.push_inputs(
        vec![
            MenuInput::UsbInserted(vec![bundle]),
            MenuInput::RotateCw, // focus=1 (BootStock)
            MenuInput::RotateCw, // focus=2 (Try Greenlight 2.0.0)
            MenuInput::RotateCw, // focus=3 (Install Greenlight 2.0.0)
            MenuInput::OkPress,  // enters ConfirmInstall (focus=0 Cancel)
            MenuInput::RotateCw, // focus=1 ("Install Greenlight 2.0.0")
            MenuInput::OkPress,  // triggers MenuAction::InstallUsb!
        ],
        Some("/dev/sda1"),
    );
    // Step 2: ActionComplete(Install) auto-restarts in 3 s (or immediate OK) WITHOUT requiring
    // physical USB unplug (MZB1_ACTION_INSTALL_COMPLETE boots straight into custom OS)!
    hw.push_inputs(
        vec![MenuInput::Tick1s, MenuInput::Tick1s, MenuInput::Tick1s],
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
            // UsbInserted keeps cursor pinned on Boot Mazda Connect (focus=1 -> focus=1)!
            MenuInput::UsbInserted(vec![update_usb]),
            MenuInput::RotateCw, // focus=2 (Restore Factory)
            MenuInput::RotateCw, // focus=3 (Try Greenlight 2.1.0)
            MenuInput::RotateCw, // focus=4 (Upgrade Greenlight 2.1.0)
            MenuInput::OkPress,  // ConfirmInstall
            MenuInput::RotateCw, // focus=1 (Upgrade/Install)
            MenuInput::OkPress,  // triggers single-slot OS update
        ],
        Some("/dev/sda1"),
    );
    // Immediate OK on ActionComplete(Update) restarts cleanly even while USB stays plugged in!
    hw.push_inputs(vec![MenuInput::OkPress], None);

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
            MenuInput::UsbInserted(vec![sample_usb_bundle("DemoOS", "0.9.0")]),
            MenuInput::RotateCw, // focus=1 (BootStock)
            MenuInput::RotateCw, // focus=2 (RestoreFactory)
            MenuInput::RotateCw, // focus=3 (Try DemoOS 0.9.0)
            MenuInput::OkPress,  // triggers TryUsb
        ],
        Some("/dev/sda1"),
    );
    let exit_try =
        run_stage2_session(&Stage2SessionConfig::default(), &mut store_try, &mut hw_try).unwrap();
    assert_eq!(
        exit_try,
        Stage2ExitReason::TriedUsb {
            os_name: "DemoOS".to_string()
        }
    );

    // 3. Zero-USB Restore Factory (no USB stick required!) -> Restore Complete (3s auto-restart) -> Restart!
    let mut store_rst =
        InMemoryBootControlStore::with_state(sample_installed_snapshot("Greenlight", "1.0.0", 0));
    let mut hw_rst = ScriptedStage2Hw::new();
    hw_rst.push_inputs(
        vec![
            MenuInput::RotateCw,
            MenuInput::RotateCw, // focus=2 ("Restore Factory")
            MenuInput::OkPress,  // ConfirmUninstall (focus=0 Cancel)
            MenuInput::RotateCw, // focus=1 ("Restore Factory")
            MenuInput::OkPress,  // UninstallStock (Zero-USB!)
        ],
        None,
    );
    hw_rst.push_inputs(
        vec![MenuInput::Tick1s, MenuInput::Tick1s, MenuInput::Tick1s],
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
            media_removed: true,
            auto_restart_s: Some(DEFAULT_COMPLETE_AUTO_RESTART_S),
        })
    ));
}

#[test]
fn stage2_recovery_and_error_screens_recover_cleanly() {
    // 1. 3x failed boots automatically enter Recovery screen; OK boots Stock Mazda Connect!
    let mut store_rec =
        InMemoryBootControlStore::with_state(sample_installed_snapshot("Greenlight", "1.0.0", 3));
    let mut hw_rec = ScriptedStage2Hw::new();
    hw_rec.push_inputs(vec![MenuInput::OkPress], None);
    let exit_rec =
        run_stage2_session(&Stage2SessionConfig::default(), &mut store_rec, &mut hw_rec).unwrap();
    assert_eq!(exit_rec, Stage2ExitReason::BootedStock);
    assert!(matches!(hw_rec.screens_seen[0], Screen::Recovery { .. }));

    // 2. Pre-write failure shows calm Error(can_return_to_menu=true) -> OK returns to Main -> Boot Stock!
    let mut store_err =
        InMemoryBootControlStore::with_state(sample_installed_snapshot("Greenlight", "1.0.0", 0));
    let mut hw_err = ScriptedStage2Hw::new();
    hw_err.boot_installed_result = Err("corrupt OS kernel".to_string());
    hw_err.push_inputs(vec![MenuInput::OkPress], None); // BootInstalled fails -> Error screen
    hw_err.push_inputs(
        vec![
            MenuInput::OkPress,  // Error(can_return_to_menu=true) -> returns to Main!
            MenuInput::RotateCw, // focus=1 Boot Mazda Connect
            MenuInput::OkPress,  // BootStock succeeds!
        ],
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

    let try_args = build_stage2_try_usb_args(Path::new("/run/mzd-boot/usb/greenlight.mzd"), None);
    assert_eq!(try_args[0], "boot");
    assert!(try_args.contains(&"--bundle".to_string()));
    assert!(try_args.contains(&"/run/mzd-boot/usb/greenlight.mzd".to_string()));
    assert!(try_args.contains(&"mzd_boot.live_usb=1".to_string()));
    assert!(!try_args.contains(&"--kexec-module".to_string()));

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
            state.set_usb_bundles(vec![usb_bundle_for_cancel.clone()]);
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
    hw.push_inputs(vec![MenuInput::OkPress], None);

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
            MenuInput::UsbInserted(vec![bundle]),
            MenuInput::RotateCw, // focus=1 (BootStock)
            MenuInput::RotateCw, // focus=2 (Try)
            MenuInput::RotateCw, // focus=3 (Install)
            MenuInput::OkPress,
            MenuInput::RotateCw,
            MenuInput::OkPress,
        ],
        Some("/dev/sda1"),
        Some(10_800),
    );
    hw.push_inputs(vec![MenuInput::OkPress], None); // Restart from LowBatteryPreWrite
    let exit = run_stage2_session(&Stage2SessionConfig::default(), &mut store, &mut hw)
        .expect("low battery session");
    assert_eq!(exit, Stage2ExitReason::RestartRequested);
    assert_eq!(hw.actions_log, vec!["reboot"]); // execute_first_time_install NEVER ran!
    assert!(matches!(
        hw.screens_seen.last(),
        Some(Screen::Error {
            kind: ErrorScreenKind::LowBatteryPreWrite {
                code: error_report::ERR_BATT_LOW,
                ..
            },
            can_return_to_menu: false,
        })
    ));
    assert_eq!(hw.errors_recorded.len(), 1);
    assert_eq!(hw.errors_recorded[0].0, error_report::ERR_BATT_LOW);

    // 2. Installed car Restore Factory with 10,999 mV refuses -> Back to Menu -> Boot Stock!
    let mut store_rst =
        InMemoryBootControlStore::with_state(sample_installed_snapshot("Greenlight", "2.0.0", 0));
    let mut hw_rst = ScriptedStage2Hw::new();
    hw_rst.push_inputs_with_battery(
        vec![
            MenuInput::RotateCw,
            MenuInput::RotateCw,
            MenuInput::OkPress,
            MenuInput::RotateCw,
            MenuInput::OkPress,
        ],
        None,
        Some(10_999),
    );
    hw_rst.push_inputs(
        vec![
            MenuInput::OkPress,  // Back to Menu (can_return_to_menu = true!)
            MenuInput::RotateCw, // focus=1 Boot Mazda Connect
            MenuInput::OkPress,
        ],
        None,
    );
    let exit_rst = run_stage2_session(&Stage2SessionConfig::default(), &mut store_rst, &mut hw_rst)
        .expect("low battery restore refusal");
    assert_eq!(exit_rst, Stage2ExitReason::BootedStock);
    assert_eq!(hw_rst.actions_log, vec!["boot_stock"]);
    assert!(matches!(
        hw_rst.screens_seen[1],
        Screen::Error {
            kind: ErrorScreenKind::LowBatteryPreWrite {
                code: error_report::ERR_BATT_LOW,
                ..
            },
            can_return_to_menu: true,
        }
    ));
    assert_eq!(hw_rst.errors_recorded.len(), 1);
    assert_eq!(hw_rst.errors_recorded[0].0, error_report::ERR_BATT_LOW);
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
    usb_dev.initramfs_sha256 = Some(sha_new.clone());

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
    usb_other.initramfs_sha256 = Some(sha_new);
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
            MenuInput::UsbInserted(vec![other_usb]),
            MenuInput::RotateCw, // focus=1 (BootStock)
            MenuInput::RotateCw, // focus=2 (RestoreFactory)
            MenuInput::RotateCw, // focus=3 (Try OtherOS 1.0.0)
            MenuInput::RotateCw, // focus=4 (Install OtherOS 1.0.0)
            MenuInput::OkPress,  // ConfirmInstall (Install button)
            MenuInput::RotateCw, // focus=1 (Install)
            MenuInput::OkPress,  // triggers single-slot OS swap
        ],
        Some("/dev/sda1"),
    );
    hw.push_inputs(vec![MenuInput::OkPress], None);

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

#[test]
fn stage2_apply_staged_update_happy_path_and_missing_error_and_resume() {
    use crate::pid1_helper::{ReexecResumeAction, ReexecResumePlan, ReexecResumeSource};

    // 1. next-action = apply-staged-update happy path: verifies staged bundle, checks self-reexec,
    //    runs execute_os_update(OsUpdateSource::Staged), enters ActionComplete(Update) -> Restart!
    let mut store =
        InMemoryBootControlStore::with_state(sample_installed_snapshot("Greenlight", "2.0.0", 0));
    store.next_action = Some(Stage2BootIntent::ApplyStagedUpdate);
    let mut hw = ScriptedStage2Hw::new();
    hw.staged_bundle_result = Some(Ok(sample_usb_bundle("Greenlight", "2.1.0")));
    hw.push_inputs(vec![MenuInput::OkPress], None);

    let exit = run_stage2_session(&Stage2SessionConfig::default(), &mut store, &mut hw).unwrap();
    assert_eq!(exit, Stage2ExitReason::RestartRequested);
    assert_eq!(hw.actions_log, vec!["staged_update:Greenlight", "reboot"]);
    assert_eq!(
        hw.reexec_requests_seen,
        vec![(ReexecResumeSource::Staged, ReexecResumeAction::Update)]
    );
    assert!(matches!(
        hw.screens_seen.first(),
        Some(Screen::ActionComplete {
            kind: CompleteKind::Update,
            ..
        })
    ));

    // 2. Missing/corrupt staged update invokes on_stage2_error and shows E-UPD-STAGED-MISSING!
    let mut store_miss =
        InMemoryBootControlStore::with_state(sample_installed_snapshot("Greenlight", "2.0.0", 0));
    store_miss.next_action = Some(Stage2BootIntent::ApplyStagedUpdate);
    let mut hw_miss = ScriptedStage2Hw::new();
    hw_miss.staged_bundle_result = Some(Err((
        error_report::ERR_UPD_STAGED_MISSING,
        "staged update directory missing".to_string(),
    )));
    hw_miss.push_inputs(
        vec![
            MenuInput::OkPress,  // Error -> Main
            MenuInput::RotateCw, // focus=1 Boot Mazda Connect
            MenuInput::OkPress,
        ],
        None,
    );
    let exit_miss = run_stage2_session(
        &Stage2SessionConfig::default(),
        &mut store_miss,
        &mut hw_miss,
    )
    .unwrap();
    assert_eq!(exit_miss, Stage2ExitReason::BootedStock);
    assert_eq!(hw_miss.errors_recorded.len(), 1);
    assert_eq!(
        hw_miss.errors_recorded[0].0,
        error_report::ERR_UPD_STAGED_MISSING
    );
    assert!(matches!(
        &hw_miss.screens_seen[0],
        Screen::Error {
            kind: ErrorScreenKind::UpdateFailedPreWrite {
                code: error_report::ERR_UPD_STAGED_MISSING,
                detail,
            },
            can_return_to_menu: true,
        } if detail.contains("missing")
    ));

    // 3. Upfront rootfs_install_error refuses before execute_os_update with E-UPD-ROOTFS!
    let mut store_rf =
        InMemoryBootControlStore::with_state(sample_installed_snapshot("Greenlight", "2.0.0", 0));
    store_rf.next_action = Some(Stage2BootIntent::ApplyStagedUpdate);
    let mut hw_rf = ScriptedStage2Hw::new();
    let mut bad_bundle = sample_usb_bundle("Greenlight", "2.1.0");
    bad_bundle.rootfs_install_error = Some("bundle initramfs is gzip".to_string());
    hw_rf.staged_bundle_result = Some(Ok(bad_bundle));
    hw_rf.push_inputs(
        vec![MenuInput::OkPress, MenuInput::RotateCw, MenuInput::OkPress],
        None,
    );
    let _ = run_stage2_session(&Stage2SessionConfig::default(), &mut store_rf, &mut hw_rf).unwrap();
    assert_eq!(hw_rf.actions_log, vec!["boot_stock"]);
    assert_eq!(hw_rf.errors_recorded[0].0, error_report::ERR_UPD_ROOTFS);

    // 4. Event-driven USB self-reexec resume executes confirmed update immediately without re-prompting!
    let mut store_res =
        InMemoryBootControlStore::with_state(sample_installed_snapshot("Greenlight", "2.0.0", 0));
    let mut hw_res = ScriptedStage2Hw::new();
    hw_res.pending_resume = Some(ReexecResumePlan {
        source: ReexecResumeSource::Usb,
        dev: Some("/dev/sda1".to_string()),
        bundle_rel: "boot".to_string(),
        action: ReexecResumeAction::Update,
        lvds_awake: true,
    });
    hw_res.resumed_usb_result = Some(Ok((
        sample_usb_bundle("Greenlight", "2.2.0"),
        PathBuf::from("/dev/sda1"),
    )));
    hw_res.push_inputs(vec![MenuInput::OkPress], None);
    let exit_res =
        run_stage2_session(&Stage2SessionConfig::default(), &mut store_res, &mut hw_res).unwrap();
    assert_eq!(exit_res, Stage2ExitReason::RestartRequested);
    assert_eq!(hw_res.actions_log, vec!["os_update:Greenlight", "reboot"]);

    // 5. Mzb1BootControlStore prioritizes next-action = apply-staged-update over MZB1 BootMenu!
    let tmp = TempDir::new("mzb1-staged-intent");
    let data_root = tmp.path().join("p4");
    fs::create_dir_all(data_root.join("mzd-boot")).unwrap();
    let boot1 = tmp.path().join("boot1.img");
    fs::write(&boot1, vec![0u8; 1024 * 1024]).unwrap();
    let mut mzb_store = Mzb1BootControlStore::new(&data_root, Some(boot1), None, true, false);
    mzb_store
        .write_mzb1_block(&Mzb1ControlBlock {
            seq: 1,
            next_action: Mzb1NextAction::BootMenu,
            ..Mzb1ControlBlock::default()
        })
        .unwrap();
    fs::write(
        data_root.join(NEXT_ACTION_REL_PATH),
        "apply-staged-update\n",
    )
    .unwrap();
    assert_eq!(
        mzb_store.consume_next_action(),
        Some(Stage2BootIntent::ApplyStagedUpdate)
    );
    assert!(!data_root.join(NEXT_ACTION_REL_PATH).exists());
}

#[test]
fn stage2_reexec_install_action_routes_to_first_install_and_fatal_reexec_surfaces_error() {
    use crate::pid1_helper::{ReexecResumeAction, ReexecResumePlan, ReexecResumeSource};

    // 1. Post-reexec resume MUST honor plan.action == Install even when is_first_time_install == false.
    let mut store_res =
        InMemoryBootControlStore::with_state(sample_installed_snapshot("Greenlight", "2.0.0", 0));
    let mut hw_res = ScriptedStage2Hw::new();
    hw_res.pending_resume = Some(ReexecResumePlan {
        source: ReexecResumeSource::Usb,
        dev: Some("/dev/sda1".to_string()),
        bundle_rel: "greenlight.mzd".to_string(),
        action: ReexecResumeAction::Install,
        lvds_awake: false,
    });
    hw_res.resumed_usb_result = Some(Ok((
        sample_usb_bundle("Greenlight", "2.0.0"),
        PathBuf::from("/dev/sda1"),
    )));
    hw_res.push_inputs(vec![MenuInput::OkPress], None);
    let exit_res =
        run_stage2_session(&Stage2SessionConfig::default(), &mut store_res, &mut hw_res).unwrap();
    assert_eq!(exit_res, Stage2ExitReason::RestartRequested);
    assert_eq!(
        hw_res.actions_log,
        vec!["first_install:Greenlight", "reboot"]
    );

    // 2. Fatal SelfReexecError (e.g. execve + USB RO remount failure) MUST enter Screen::Error
    //    and NEVER fall through to execute_os_update against an unmounted directory!
    let mut store_fat =
        InMemoryBootControlStore::with_state(sample_installed_snapshot("Greenlight", "2.0.0", 0));
    let mut hw_fat = ScriptedStage2Hw::new();
    hw_fat.reexec_error = Some(SelfReexecError::Fatal {
        code: error_report::ERR_UPD_RESUME,
        detail: "USB RO remount failed after execve error".to_string(),
    });
    hw_fat.steps.push_back(Box::new(|state, _| {
        let b = sample_usb_bundle("Greenlight", "2.1.0");
        state.set_usb_bundles(vec![b.clone()]);
        Stage2MenuRunResult {
            action: MenuAction::InstallUsb(Box::new(b)),
            usb_dev: Some(PathBuf::from("/dev/sda1")),
            last_battery_mv: Some(12_400),
        }
    }));
    hw_fat.push_inputs(
        vec![MenuInput::OkPress, MenuInput::RotateCw, MenuInput::OkPress],
        None,
    );
    let exit_fat =
        run_stage2_session(&Stage2SessionConfig::default(), &mut store_fat, &mut hw_fat).unwrap();
    assert_eq!(exit_fat, Stage2ExitReason::BootedStock);
    assert_eq!(hw_fat.actions_log, vec!["boot_stock"]);
    assert_eq!(hw_fat.errors_recorded[0].0, error_report::ERR_UPD_RESUME);
}

#[test]
fn post_up_confirm_install_back_reaches_main_menu_and_bone_stock_exits_to_caller() {
    use mzd_boot_layout::RegionProfile;
    use mzd_boot_menu::state::{MainMenuItem, ReturnScreen};

    // 1. Post-.up CMU (existing p3/p4 + live FactoryStock /dev/ffx00) launched straight to
    //    ConfirmInstall from Stock Mazda Connect (`cancel_exits_to_stock: true`):
    //    Back/Cancel MUST reach MainWithUsb so Restore Factory is never hidden!
    let mut post_up_snap = sample_installed_snapshot("Greenlight", "2.0.0", 0);
    post_up_snap.ffx00_is_factory_stock = true;
    let mut store = InMemoryBootControlStore::with_state(post_up_snap);
    let cfg = Stage2SessionConfig {
        initial_screen: Stage2InitialScreen::ConfirmInstall,
        cancel_exits_to_stock: true,
        detected_region: RegionProfile::Na,
        ..Stage2SessionConfig::default()
    };
    let usb_bundle = sample_usb_bundle("Greenlight", "2.1.0");
    let mut hw = ScriptedStage2Hw::new();
    hw.steps.push_back(Box::new(move |state, _store| {
        assert_eq!(state.confirm_return_to, ReturnScreen::MainWithUsb);
        state.set_usb_bundles(vec![usb_bundle.clone()]);
        state.apply_initial_screen(InitialScreen::ConfirmInstall);
        assert_eq!(
            state.screen,
            Screen::ConfirmInstall {
                focus: 0,
                return_to: ReturnScreen::MainWithUsb,
            }
        );
        // Pressing Back reaches MainWithUsb with RestoreFactory visible!
        assert_eq!(state.handle_input(MenuInput::Back), MenuAction::None);
        assert_eq!(state.screen, Screen::MainWithUsb { focus: 0 });
        assert!(
            state
                .main_menu_items()
                .contains(&MainMenuItem::RestoreFactory),
            "RestoreFactory must be reachable from post-.up ConfirmInstall Back"
        );
        // Rotate to Boot Mazda Connect (focus = 1) and exit cleanly
        assert_eq!(state.handle_input(MenuInput::RotateCw), MenuAction::None);
        Stage2MenuRunResult {
            action: state.handle_input(MenuInput::OkPress),
            usb_dev: Some(PathBuf::from("/dev/sda1")),
            last_battery_mv: Some(12_400),
        }
    }));
    let exit = run_stage2_session(&cfg, &mut store, &mut hw).expect("post-.up session");
    assert_eq!(exit, Stage2ExitReason::BootedStock);
    assert_eq!(hw.actions_log, vec!["boot_stock"]);

    // 2. First-time install on bone-stock CMU across all regions returns ExitToCaller.
    let empty_store = InMemoryBootControlStore::empty();
    for region in [RegionProfile::Na, RegionProfile::Adr4a, RegionProfile::Eu] {
        let state = build_initial_menu_state(
            &empty_store,
            &Stage2SessionConfig {
                detected_region: region,
                ..Stage2SessionConfig::default()
            },
        );
        assert_eq!(state.confirm_return_to, ReturnScreen::ExitToCaller);
        assert!(state.is_first_time_install);
        assert!(!state.allow_uninstall);
    }
}

#[test]
fn incomplete_recovery_confirm_install_back_reaches_main_menu_and_restore_factory() {
    use mzd_boot_layout::RegionProfile;
    use mzd_boot_menu::state::{MainMenuItem, ReturnScreen};

    let usb_bundle = sample_usb_bundle("Greenlight", "2.1.0");
    let cfg = Stage2SessionConfig {
        initial_screen: Stage2InitialScreen::ConfirmInstall,
        cancel_exits_to_stock: true,
        detected_region: RegionProfile::Na,
        ..Stage2SessionConfig::default()
    };

    // Case 1: Interrupted Restore Factory (2-part MBR + Stock Sector 0 + p4 deleted so
    // `os_meta: None` + residual MZB1 on boot1) -> `IncompleteRecovery`.
    // Case 2: Interrupted first-time Install (4-part MBR committed before p3/p4/MZB1 so
    // `store.load()` returns `Ok(None)`) -> `IncompleteRecovery`.
    let mut interrupted_restore_store = InMemoryBootControlStore::with_state(Stage2BootSnapshot {
        os_meta: None,
        default_os: DefaultOs::Custom,
        trial_pending: false,
        boot_attempts: 0,
        max_attempts: 3,
        mzd_boot_sha256: None,
        ffx00_is_factory_stock: true,
    });
    let mut interrupted_install_store = InMemoryBootControlStore::empty();

    for (label, store, detail) in [
        (
            "interrupted_restore",
            &mut interrupted_restore_store,
            "2-partition MBR with Stock TOOB but residual MZB1 on boot1",
        ),
        (
            "interrupted_install",
            &mut interrupted_install_store,
            "4-partition eMMC without finalized Stage 1 + MZB1 commit",
        ),
    ] {
        let mut hw = ScriptedStage2Hw::new();
        hw.storage_state = CmuStorageState::IncompleteRecovery {
            detail: detail.to_string(),
        };
        let b = usb_bundle.clone();
        hw.steps.push_back(Box::new(move |state, _store| {
            assert!(
                state.allow_uninstall,
                "{label}: allow_uninstall MUST stay enabled on IncompleteRecovery"
            );
            assert_eq!(
                state.confirm_return_to,
                ReturnScreen::MainWithUsb,
                "{label}: Back from ConfirmInstall MUST reach MainWithUsb"
            );
            state.set_usb_bundles(vec![b.clone()]);
            state.apply_initial_screen(InitialScreen::ConfirmInstall);
            assert_eq!(
                state.screen,
                Screen::ConfirmInstall {
                    focus: 0,
                    return_to: ReturnScreen::MainWithUsb,
                }
            );
            // Back -> MainWithUsb -> rotate to RestoreFactory (index 2) -> ConfirmUninstall -> OK
            assert_eq!(state.handle_input(MenuInput::Back), MenuAction::None);
            assert_eq!(state.screen, Screen::MainWithUsb { focus: 0 });
            let items = state.main_menu_items();
            let rf_idx = items
                .iter()
                .position(|i| *i == MainMenuItem::RestoreFactory)
                .expect("RestoreFactory MUST be listed in MainWithUsb");
            for _ in 0..rf_idx {
                assert_eq!(state.handle_input(MenuInput::RotateCw), MenuAction::None);
            }
            assert_eq!(state.handle_input(MenuInput::OkPress), MenuAction::None);
            assert!(matches!(state.screen, Screen::ConfirmUninstall { .. }));
            // Default focus on ConfirmUninstall is Cancel (0); rotate CW to Restore Factory (1)
            assert_eq!(state.handle_input(MenuInput::RotateCw), MenuAction::None);
            Stage2MenuRunResult {
                action: state.handle_input(MenuInput::OkPress),
                usb_dev: None,
                last_battery_mv: Some(12_400),
            }
        }));
        // ActionComplete -> Restart
        hw.push_inputs(vec![MenuInput::OkPress], None);

        let exit = run_stage2_session(&cfg, store, &mut hw).expect("incomplete recovery session");
        assert_eq!(exit, Stage2ExitReason::RestartRequested, "{label}");
        assert!(
            hw.actions_log
                .iter()
                .any(|a| a.starts_with("restore_factory:")),
            "{label}: Restore Factory action must execute cleanly (got {:?})",
            hw.actions_log
        );
    }
}

#[test]
fn boot_stock_transition_respects_live_ffx00_and_never_rearms_zombie_mzb1() {
    use crate::sha256::Sha256;
    use mzd_boot_layout::mzb1::MZB1_STAGE1_ABI_V2;

    let tmp = TempDir::new("boot-stock-transition");
    let data_dir = tmp.path().join("p4");
    let p3_dir = tmp.path().join("p3");
    let boot1 = tmp.path().join("boot1.img");
    let ffx_stock = tmp.path().join("ffx00-stock.img");
    let ffx_stage1 = tmp.path().join("ffx00-stage1.img");
    let ffx_missing = tmp.path().join("ffx00-missing.img");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&p3_dir).unwrap();

    // Build real synthetic FactoryStock and Stage 1 2-entry `/dev/ffx00` images.
    let mut stock_bytes = vec![0xfeu8; crate::FFX00_TOTAL_BYTES as usize];
    stock_bytes[0..4].copy_from_slice(&0x424f_4f54u32.to_le_bytes());
    stock_bytes[4..8].copy_from_slice(&3u32.to_le_bytes());
    for (idx, (k, pbytes, start, nsec)) in [
        (0u32, 2_404_776u32, 1u32, 4_697u32),
        (2u32, 125u32, 4_698u32, 1u32),
        (1u32, 1_579_277u32, 4_699u32, 3_085u32),
    ]
    .iter()
    .enumerate()
    {
        let off = 0x40 + idx * 20;
        stock_bytes[off..off + 4].copy_from_slice(&k.to_le_bytes());
        stock_bytes[off + 4..off + 8].copy_from_slice(&20u32.to_le_bytes());
        stock_bytes[off + 8..off + 12].copy_from_slice(&pbytes.to_le_bytes());
        stock_bytes[off + 12..off + 16].copy_from_slice(&start.to_le_bytes());
        stock_bytes[off + 16..off + 20].copy_from_slice(&nsec.to_le_bytes());
    }
    fs::write(&ffx_stock, &stock_bytes).unwrap();

    let mut stage1_bytes = stock_bytes;
    let s1_s0 = crate::build_option_a2_toob_sector(78_548, 154, 23).unwrap();
    stage1_bytes[..512].copy_from_slice(&s1_s0);
    fs::write(&ffx_stage1, &stage1_bytes).unwrap();

    let zimg = p3_dir.join("stock-zimage");
    let initrd = p3_dir.join("stock-initrd");

    // 1. Live FactoryStock `/dev/ffx00` + valid MZB1 (`next_action = None`):
    //    MUST reboot directly with ZERO writes to `boot1` (no zombie `BootStock` armed!).
    fs::write(&boot1, vec![0u8; 512 * 1024]).unwrap();
    write_mzb1_atomic_to_boot1(
        &boot1,
        &Mzb1ControlBlock {
            seq: 1,
            min_stage1_abi: MZB1_STAGE1_ABI_V2,
            next_action: Mzb1NextAction::None,
            ..Mzb1ControlBlock::default()
        },
        true,
    )
    .unwrap();
    let boot1_before_sha = Sha256::hash_bytes(&fs::read(&boot1).unwrap());
    let mut store = Mzb1BootControlStore::new(
        &data_dir,
        Some(boot1.clone()),
        Some(ffx_stock.clone()),
        true,
        false,
    );
    assert_eq!(
        resolve_boot_stock_transition(&ffx_stock, &mut store, &zimg, &initrd, true).unwrap(),
        BootStockTransition::RebootToStock
    );
    assert_eq!(
        Sha256::hash_bytes(&fs::read(&boot1).unwrap()),
        boot1_before_sha,
        "FactoryStock /dev/ffx00 must NOT write Mzb1NextAction::BootStock to boot1"
    );
    assert_eq!(store.consume_next_action(), None);

    // 2. Pre-existing stale `Mzb1NextAction::BootStock` + live FactoryStock `/dev/ffx00`:
    //    `consume_next_action()` clears `BootStock` -> `resolve_boot_stock_transition` returns
    //    `RebootToStock` without re-arming -> next Stage 2 launch sees `None` (self-healed!).
    store
        .set_mzb1_next_action(Mzb1NextAction::BootStock)
        .unwrap();
    assert_eq!(
        store.consume_next_action(),
        Some(Stage2BootIntent::BootStock)
    );
    assert_eq!(
        resolve_boot_stock_transition(&ffx_stock, &mut store, &zimg, &initrd, true).unwrap(),
        BootStockTransition::RebootToStock
    );
    assert_eq!(
        store.read_mzb1().unwrap().unwrap().block.next_action,
        Mzb1NextAction::None,
        "FactoryStock path must self-heal stale BootStock without re-arming"
    );
    assert_eq!(store.consume_next_action(), None);

    // 3. Installed Stage 1 `/dev/ffx00` + valid MZB1 -> arms `BootStock` and returns RebootToStock.
    assert_eq!(
        resolve_boot_stock_transition(&ffx_stage1, &mut store, &zimg, &initrd, true).unwrap(),
        BootStockTransition::RebootToStock
    );
    assert_eq!(
        store.read_mzb1().unwrap().unwrap().block.next_action,
        Mzb1NextAction::BootStock
    );

    // 4. Installed Stage 1 `/dev/ffx00` + NO MZB1 + missing p3 images MUST fail closed EVEN when
    //    `has_p3_or_p4 == false` (never blindly reboot into non-FactoryStock `/dev/ffx00`!).
    let mut empty_store = Mzb1BootControlStore::new(&data_dir, None, None, true, false);
    let err_stage1 =
        resolve_boot_stock_transition(&ffx_stage1, &mut empty_store, &zimg, &initrd, false)
            .expect_err("proven non-FactoryStock /dev/ffx00 without MZB1 or p3 must fail closed");
    assert!(err_stage1.contains("Stage 2 factory Stock images missing"));
    assert!(!err_stage1.contains("probe failed"));

    // 5. Installed Stage 1 `/dev/ffx00` + NO MZB1 + p3 stock images present -> KexecP3Stock.
    fs::write(&zimg, b"zimg").unwrap();
    fs::write(&initrd, b"initrd").unwrap();
    assert_eq!(
        resolve_boot_stock_transition(&ffx_stage1, &mut empty_store, &zimg, &initrd, true).unwrap(),
        BootStockTransition::KexecP3Stock
    );
    fs::remove_file(&zimg).unwrap();
    fs::remove_file(&initrd).unwrap();

    // 6. `/dev/ffx00` probe error + NO MZB1 + missing p3 images:
    //    - `has_p3_or_p4 == false` -> Bone-Stock fallback `RebootToStock`
    //    - `has_p3_or_p4 == true`  -> fail closed propagating the `/dev/ffx00` probe error!
    assert_eq!(
        resolve_boot_stock_transition(&ffx_missing, &mut empty_store, &zimg, &initrd, false)
            .unwrap(),
        BootStockTransition::RebootToStock
    );
    let err_probe =
        resolve_boot_stock_transition(&ffx_missing, &mut empty_store, &zimg, &initrd, true)
            .expect_err(
                "ffx00 probe failure with p3/p4 present and missing images must fail closed",
            );
    assert!(err_probe.contains("Stage 2 factory Stock images missing"));
    assert!(
        err_probe.contains("probe failed:"),
        "expected /dev/ffx00 probe error propagated, got: {err_probe}"
    );
}

#[test]
fn power_cut_after_os_meta_before_mzb1_retries_first_time_install_and_exposes_restore() {
    use mzd_boot_layout::RegionProfile;
    use mzd_boot_menu::state::{MainMenuItem, ReturnScreen};

    // Simulate power cut between writing `p4:/mzd-boot/os/meta.toml` (~90%) and `write_mzb1_guarded`
    // (92%): `os_meta` is Some, `/dev/ffx00` is still FactoryStock, `boot1` has NO MZB1 yet, and
    // Guard #3 classifies `IncompleteRecovery`.
    let mut snap = sample_installed_snapshot("Greenlight", "2.0.0", 0);
    snap.ffx00_is_factory_stock = true;
    let mut store = InMemoryBootControlStore::with_state(snap);
    store.has_mzb1 = false;

    let usb_bundle = sample_usb_bundle("Greenlight", "2.0.0");
    let cfg = Stage2SessionConfig {
        initial_screen: Stage2InitialScreen::ConfirmInstall,
        cancel_exits_to_stock: true,
        detected_region: RegionProfile::Na,
        ..Stage2SessionConfig::default()
    };

    let mut hw = ScriptedStage2Hw::new();
    hw.storage_state = CmuStorageState::IncompleteRecovery {
        detail: "4-partition eMMC without finalized Stage 1 + MZB1 commit".to_string(),
    };
    let b = usb_bundle.clone();
    hw.steps.push_back(Box::new(move |state, _store| {
        assert!(
            state.is_first_time_install,
            "os_meta.is_some() && !has_valid_mzb1 MUST treat install as first-time so retry runs execute_first_time_install (never ERR_UPD_MZB1!)"
        );
        assert!(state.allow_uninstall);
        assert!(state.cancel_exits_to_stock);
        assert_eq!(state.confirm_return_to, ReturnScreen::MainWithUsb);
        state.set_usb_bundles(vec![b.clone()]);
        state.apply_initial_screen(InitialScreen::ConfirmInstall);
        // Back -> MainWithUsb keeps RestoreFactory reachable, then Back from MainWithUsb exits to Stock!
        assert_eq!(state.handle_input(MenuInput::Back), MenuAction::None);
        assert_eq!(state.screen, Screen::MainWithUsb { focus: 0 });
        assert!(
            state
                .main_menu_items()
                .contains(&MainMenuItem::RestoreFactory)
        );
        assert_eq!(state.handle_input(MenuInput::Back), MenuAction::BootStock);
        // Now select Install from ConfirmInstall (simulate confirming Install on retry):
        Stage2MenuRunResult {
            action: MenuAction::InstallUsb(Box::new(b.clone())),
            usb_dev: Some(PathBuf::from("/dev/sda1")),
            last_battery_mv: Some(12_400),
        }
    }));
    hw.push_inputs(vec![MenuInput::OkPress], None);

    let exit = run_stage2_session(&cfg, &mut store, &mut hw).expect("retry install session");
    assert_eq!(exit, Stage2ExitReason::RestartRequested);
    assert!(
        hw.actions_log
            .iter()
            .any(|a| a.starts_with("first_install:")),
        "must route retry to execute_first_time_install, got {:?}",
        hw.actions_log
    );
    assert!(
        !hw.actions_log.iter().any(|a| a.starts_with("os_update:")),
        "must NOT route missing-MZB1 retry to execute_os_update"
    );
}

#[test]
fn prepare_installed_os_boot_transition_refuses_factory_stock_ffx00_with_zero_boot1_writes() {
    use crate::sha256::Sha256;
    use mzd_boot_layout::mzb1::MZB1_STAGE1_ABI_V2;

    let tmp = TempDir::new("boot-os-transition");
    let data_dir = tmp.path().join("p4");
    let boot_dir = data_dir.join(mzd_boot_layout::os_meta::OS_BOOT_DIR_REL_PATH);
    let boot1 = tmp.path().join("boot1.img");
    let ffx_stock = tmp.path().join("ffx00-stock.img");
    let ffx_stage1 = tmp.path().join("ffx00-stage1.img");
    fs::create_dir_all(&boot_dir).unwrap();
    fs::write(boot_dir.join("zImage"), b"zimage").unwrap();
    fs::write(boot_dir.join("board.dtb"), b"dtb").unwrap();

    let mut stock_bytes = vec![0xfeu8; crate::FFX00_TOTAL_BYTES as usize];
    stock_bytes[0..4].copy_from_slice(&0x424f_4f54u32.to_le_bytes());
    stock_bytes[4..8].copy_from_slice(&3u32.to_le_bytes());
    for (idx, (k, pbytes, start, nsec)) in [
        (0u32, 2_404_776u32, 1u32, 4_697u32),
        (2u32, 125u32, 4_698u32, 1u32),
        (1u32, 1_579_277u32, 4_699u32, 3_085u32),
    ]
    .iter()
    .enumerate()
    {
        let off = 0x40 + idx * 20;
        stock_bytes[off..off + 4].copy_from_slice(&k.to_le_bytes());
        stock_bytes[off + 4..off + 8].copy_from_slice(&20u32.to_le_bytes());
        stock_bytes[off + 8..off + 12].copy_from_slice(&pbytes.to_le_bytes());
        stock_bytes[off + 12..off + 16].copy_from_slice(&start.to_le_bytes());
        stock_bytes[off + 16..off + 20].copy_from_slice(&nsec.to_le_bytes());
    }
    fs::write(&ffx_stock, &stock_bytes).unwrap();

    let mut stage1_bytes = stock_bytes;
    let s1_s0 = crate::build_option_a2_toob_sector(78_548, 154, 23).unwrap();
    stage1_bytes[..512].copy_from_slice(&s1_s0);
    fs::write(&ffx_stage1, &stage1_bytes).unwrap();

    fs::write(&boot1, vec![0u8; 512 * 1024]).unwrap();
    write_mzb1_atomic_to_boot1(
        &boot1,
        &Mzb1ControlBlock {
            seq: 1,
            min_stage1_abi: MZB1_STAGE1_ABI_V2,
            next_action: Mzb1NextAction::None,
            ..Mzb1ControlBlock::default()
        },
        true,
    )
    .unwrap();
    let boot1_before_sha = Sha256::hash_bytes(&fs::read(&boot1).unwrap());
    let mut store = Mzb1BootControlStore::new(
        &data_dir,
        Some(boot1.clone()),
        Some(ffx_stock.clone()),
        true,
        false,
    );

    // Post-`.up` (FactoryStock /dev/ffx00): MUST fail closed with clear message & ZERO boot1 writes!
    let err = prepare_installed_os_boot_transition(&ffx_stock, &boot_dir, &mut store)
        .expect_err("FactoryStock /dev/ffx00 must refuse BootInstalled");
    assert!(err.contains("Mazda Connect replaced"));
    assert_eq!(
        Sha256::hash_bytes(&fs::read(&boot1).unwrap()),
        boot1_before_sha,
        "FactoryStock /dev/ffx00 must NOT write BootCustomOnce to boot1"
    );

    // Missing/unreadable `/dev/ffx00`: MUST fail closed immediately with ZERO boot1 writes!
    let ffx_missing = tmp.path().join("ffx00-missing.img");
    let err_missing = prepare_installed_os_boot_transition(&ffx_missing, &boot_dir, &mut store)
        .expect_err("unreadable /dev/ffx00 must fail closed before touching boot1");
    assert!(err_missing.contains("cannot verify Stage 1 bootloader in"));
    assert_eq!(
        Sha256::hash_bytes(&fs::read(&boot1).unwrap()),
        boot1_before_sha,
        "unreadable /dev/ffx00 must NOT write BootCustomOnce to boot1"
    );

    // Normal Stage 1 /dev/ffx00: arms BootCustomOnce cleanly!
    prepare_installed_os_boot_transition(&ffx_stage1, &boot_dir, &mut store)
        .expect("Stage 1 /dev/ffx00 must arm BootCustomOnce");
    assert_eq!(
        store.read_mzb1().unwrap().unwrap().block.next_action,
        Mzb1NextAction::BootCustomOnce
    );
}

#[test]
fn probe_cmu_storage_classifies_two_part_mbr_with_shrunk_relfs_p1_as_incomplete_recovery() {
    use mzd_boot_layout::{
        FactoryMbrLayout, HARDWARE_EMMC_TOTAL_SECTORS, MBR_ENTRY_SIZE, MBR_SIG_OFFSET,
        MBR_SIGNATURE, MBR_TABLE_OFFSET,
    };
    use relrs::format::{BlockSize, MasterBlock};

    let tmp = TempDir::new("storage-probe-shrunk-p1");
    let emmc = tmp.path().join("emmc.img");
    let p1 = tmp.path().join("p1.relfs");
    let boot1 = tmp.path().join("boot1.img");
    let ffx00 = tmp.path().join("ffx00.img");

    let factory = FactoryMbrLayout::hardware_factory();
    let factory_p1_bytes = factory.p1.size_bytes(512).unwrap();
    let factory_p1_blocks = (factory_p1_bytes / 4096) as u32;

    let mut mbr = [0u8; 512];
    for (idx, part) in [factory.p1, factory.p2].iter().enumerate() {
        let off = MBR_TABLE_OFFSET + idx * MBR_ENTRY_SIZE;
        mbr[off + 4] = part.partition_type;
        mbr[off + 8..off + 12].copy_from_slice(&(part.start_sector as u32).to_le_bytes());
        mbr[off + 12..off + 16].copy_from_slice(&(part.sector_count as u32).to_le_bytes());
    }
    mbr[MBR_SIG_OFFSET..512].copy_from_slice(&MBR_SIGNATURE);
    fs::write(&emmc, mbr).unwrap();
    fs::write(&boot1, vec![0u8; 1024 * 1024]).unwrap();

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

    let make_mast = |total_blocks: u32| -> Vec<u8> {
        MasterBlock {
            block_size_log2: BlockSize::B4096.log2(),
            flags: 0,
            format_minor: 1,
            format_major: 2,
            block_size: BlockSize::B4096,
            total_blocks,
            created_unix_us: 1_700_000_000_000_000,
            build_id: "2175BA".to_string(),
            meta0_block: 2,
            meta1_block: 3,
            jmet0_block: 4,
            jmet1_block: 5,
            crc32: 0,
        }
        .encode(None)
        .unwrap()
    };

    // 1. Exact 1:1 unshrunk RelFS p1 -> BoneStockClean!
    fs::write(&p1, make_mast(factory_p1_blocks)).unwrap();
    assert_eq!(
        probe_cmu_storage_from_paths_with_p1(
            &emmc,
            HARDWARE_EMMC_TOTAL_SECTORS,
            Some(&p1),
            Some(&boot1),
            &ffx00,
            true,
        ),
        CmuStorageState::BoneStockClean
    );

    // 2. Power cut between Step 1 (`relrs` Block 0 shrink commit) and Step 2 (4-part MBR commit):
    //    2-part MBR + FactoryStock + shrunk RelFS p1 -> MUST classify as IncompleteRecovery!
    fs::write(&p1, make_mast(factory_p1_blocks - 4096)).unwrap();
    match probe_cmu_storage_from_paths_with_p1(
        &emmc,
        HARDWARE_EMMC_TOTAL_SECTORS,
        Some(&p1),
        Some(&boot1),
        &ffx00,
        true,
    ) {
        CmuStorageState::IncompleteRecovery { detail } => {
            assert!(detail.contains("shrunk RelFS p1"), "got: {detail}");
        }
        other => panic!("expected IncompleteRecovery for shrunk RelFS p1, got {other:?}"),
    }
}
