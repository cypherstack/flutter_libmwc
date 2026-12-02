use std::collections::HashMap;
use std::os::raw::c_char;
use std::ffi::{CString, CStr, c_void};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::Mutex as StdMutex;
use std::thread;
use std::time::{Duration, Instant};
use std::sync::Once;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use mwc_wallet_api::Owner;
use mwc_wallet_config::MQSConfig;
use mwc_wallet_libwallet::api_impl::types::{InitTxArgs, InitTxSendArgs};
use mwc_wallet_libwallet::api_impl::owner;
use mwc_wallet_libwallet::types::TxSession;
use mwc_wallet_impls::{DefaultLCProvider, DefaultWalletImpl, MWCMQSAddress, Address, AddressType, HTTPNodeClient};

use mwc_wallet_util::mwc_keychain::mnemonic;
use mwc_wallet_util::mwc_core::global::{self, ChainTypes};
use mwc_wallet_util::mwc_util::file::get_first_line;
use mwc_wallet_util::mwc_util::ZeroingString;
use mwc_wallet_util::Mutex;
use mwc_wallet_libwallet::{wallet_lock, NodeClient, WalletInst, WalletLCProvider, Error, proof::proofaddress as proofaddress, Slate, SlateCtx};
use mwc_wallet_controller::{controller, Error as MWCWalletControllerError};
use mwc_wallet_util::mwc_node_workflow::context::allocate_new_context;

use mwc_wallet_util::mwc_keychain::{Keychain, ExtKeychain};

use mwc_wallet_util::mwc_crates::secp::rand::{self, RngExt};
use mwc_wallet_util::mwc_crates::secp::{ContextFlag, Secp256k1};
use mwc_wallet_util::mwc_crates::zeroize::Zeroizing;
use mwc_wallet_util::mwc_util::init_logger as mwc_wallet_init_logger;
use mwc_wallet_util::mwc_util::logger::LoggingConfig;
use mwc_wallet_util::mwc_crates::secp::key::SecretKey;
use mwc_wallet_util::mwc_crates::ed25519_dalek::{SigningKey as DalekSecretKey, VerifyingKey as DalekPublicKey};
use android_logger::FilterBuilder;

mod slatepack;
mod strings;

/// MWC 7 serializes a slate together with the network of its context, the way
/// 5.3 did with its process-wide chain type.
fn slate_to_json_value(context_id: u32, slate: &Slate) -> Result<serde_json::Value, Error> {
    let slate = SlateCtx {
        slate: slate.clone(),
        network_name: Some(global::get_network_name(context_id)),
    };
    serde_json::to_value(&slate)
        .map_err(|e| Error::GenericError(format!("Failed to serialize slate: {}", e)))
}

/// Fix slate for MWCQT compatibility by ensuring proper version and TTL settings.
/// This function modifies the slate JSON to:
/// 1. Set block_header_version to 1 (instead of 2) for MWCQT compatibility.
/// 2. Add ttl_cutoff_height if missing (current height + 1440 blocks ≈ 24 hours).
/// 3. Ensure compact_slate flag is set to true.
fn fix_slate_for_mwcqt_compatibility(context_id: u32, slate: &Slate, current_chain_height: Option<u64>) -> Result<String, Error> {
    // Convert slate to JSON for manipulation.
    let mut slate_json_value = slate_to_json_value(context_id, slate)?;

    // Fix block_header_version for MWCQT compatibility (use version 1 instead of 2).
    if let Some(version_info) = slate_json_value.get_mut("version_info") {
        if let Some(obj) = version_info.as_object_mut() {
            obj.insert("block_header_version".to_string(), serde_json::Value::Number(serde_json::Number::from(1)));
        }
    }

    // Add ttl_cutoff_height if missing (set to current height + 1440 blocks ~= 24 hours).
    if slate_json_value.get("ttl_cutoff_height").is_none() ||
       slate_json_value.get("ttl_cutoff_height") == Some(&serde_json::Value::Null) {
        // Use current chain height if available, otherwise fall back to slate height.
        let base_height = current_chain_height
            .or_else(|| slate_json_value.get("height").and_then(|h| h.as_u64()))
            .unwrap_or(0);
        let ttl_height = base_height + 1440;
        slate_json_value["ttl_cutoff_height"] = serde_json::Value::Number(serde_json::Number::from(ttl_height));
    }

    // Ensure compact_slate is set to true.
    slate_json_value["compact_slate"] = serde_json::Value::Bool(true);

    // Convert back to JSON string.
    serde_json::to_string(&slate_json_value)
        .map_err(|e| Error::GenericError(format!("Failed to serialize fixed slate: {}", e)))
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Config {
    pub wallet_dir: String,
    pub check_node_api_http_addr: String,
    pub chain: String,
    pub account: Option<String>
}


type Wallet = Arc<
    Mutex<
        Box<
            dyn WalletInst<
                'static,
                DefaultLCProvider<'static, HTTPNodeClient, ExtKeychain>,
                HTTPNodeClient,
                ExtKeychain,
            >,
        >,
    >,
>;

macro_rules! ensure_wallet (
    ($wallet_ptr:expr, $wallet:ident) => (
        if ($wallet_ptr as *mut Wallet).as_mut().is_none() {
            println!("{}", "WALLET_IS_NOT_OPEN");
        }
        let $wallet = ($wallet_ptr as *mut Wallet).as_mut().unwrap();
    )
);

static PANIC_HOOK_INIT: Once = Once::new();
static MWC_LOGGER_INIT: Once = Once::new();

// Appends panics to ~/.stackwallet/flutter_libmwc-panic.log so worker-thread
// panics that bypass stderr still leave a trail.
fn install_panic_hook() {
    PANIC_HOOK_INIT.call_once(|| {
        let log_path = std::env::var_os("HOME")
            .map(PathBuf::from)
            .map(|p| p.join(".stackwallet/flutter_libmwc-panic.log"))
            .unwrap_or_else(|| PathBuf::from("/tmp/flutter_libmwc-panic.log"));
        if let Some(parent) = log_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let payload = info.payload();
            let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "<non-string panic payload>".to_string()
            };
            let location = info.location()
                .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
                .unwrap_or_else(|| "<unknown>".to_string());
            let backtrace = std::backtrace::Backtrace::force_capture();
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let thread = std::thread::current();
            let thread_name = thread.name().unwrap_or("<unnamed>");
            let entry = format!(
                "\n=== flutter_libmwc panic at unix={} ===\nthread: {}\nlocation: {}\nmessage: {}\nbacktrace:\n{}\n",
                timestamp, thread_name, location, msg, backtrace,
            );
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)
            {
                use std::io::Write;
                let _ = f.write_all(entry.as_bytes());
                let _ = f.flush();
            }
            previous(info);
        }));
    });
}


fn init_logger() {
    android_logger::init_once(
        AndroidConfig::default()
            .with_min_level(Level::Trace)
            .with_tag("libmwc")
            .with_filter(FilterBuilder::new().parse("debug,mwc-wallet::crate=super").build()),
    );
}

impl Config {
    fn from_str(json: &str) -> Result<Self, serde_json::error::Error> {
        let result = match  serde_json::from_str::<Config>(json) {
            Ok(config) => {
                config
            }, Err(err) => {
                return  Err(err);
            }
        };
        Ok(result)
    }
}

/// What the wallet calls need from the Dart config.
#[derive(Clone, Debug)]
struct WalletConfig {
    data_file_dir: String,
    chain_type: ChainTypes,
    node_api_secret_path: Option<String>,
    check_node_api_http_addr: String,
}

fn parse_chain_type(chain: &str) -> ChainTypes {
    match chain {
        "mainnet" => ChainTypes::Mainnet,
        "floonet" => ChainTypes::Floonet,
        "usertesting" => ChainTypes::UserTesting,
        "automatedtesting" => ChainTypes::AutomatedTesting,
        _ => ChainTypes::Floonet,
    }
}

/*
    Create Wallet config
*/
fn create_wallet_config(config: Config) -> Result<WalletConfig, Error> {
    let api_secret_path = config.wallet_dir.clone() + "/.api_secret";
    Ok(WalletConfig {
        chain_type: parse_chain_type(&config.chain),
        node_api_secret_path: if PathBuf::from(&api_secret_path).exists() {
            Some(api_secret_path)
        } else {
            None
        },
        data_file_dir: config.wallet_dir,
        check_node_api_http_addr: config.check_node_api_http_addr,
    })
}

/// Wallets made by the 5.3 plugin have a wallet_data tree created with the
/// process umask, so on desktops with umask 002 (the Ubuntu default) its
/// directories are group-writable, and MWC 7 refuses to open a wallet
/// directory that group or other can write. Clear group write where we own
/// the entry and the group is our own primary group, which is the per-user
/// group on such systems. World-writable entries and entries owned by
/// someone else are left alone for MWC 7 to reject.
#[cfg(unix)]
fn tighten_legacy_wallet_permissions(wallet_dir: &str) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use mwc_wallet_util::mwc_crates::libc;

    // SAFETY: geteuid and getegid take no arguments and cannot fail.
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let mut pending = vec![PathBuf::from(wallet_dir).join("wallet_data")];
    while let Some(path) = pending.pop() {
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        if meta.file_type().is_symlink() || meta.uid() != uid {
            continue;
        }
        let mode = meta.permissions().mode();
        if mode & 0o020 != 0 && mode & 0o002 == 0 && meta.gid() == gid {
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode & !0o020));
        }
        if meta.is_dir() {
            if let Ok(entries) = std::fs::read_dir(&path) {
                pending.extend(entries.flatten().map(|entry| entry.path()));
            }
        }
    }
}

#[cfg(not(unix))]
fn tighten_legacy_wallet_permissions(_wallet_dir: &str) {}

fn node_api_secret(config: &WalletConfig) -> Result<Option<Zeroizing<String>>, Error> {
    get_first_line(config.node_api_secret_path.clone())
        .map(|secret| secret.map(Zeroizing::new))
        .map_err(|e| Error::GenericError(format!("Unable to read the node API secret, {}", e)))
}

// MWC 7 keeps the chain type and other per-wallet state under a context id,
// and a process can hold only 60 of them. Every call that names a wallet
// directory reuses that directory's context, so opening the same wallet again
// does not use up another one. Calls without a wallet (chain height, address
// and slatepack checks) share one context per chain type. Contexts live as
// long as the process: a handle Dart still holds may refer to one.
static WALLET_CONTEXTS: StdMutex<Option<HashMap<(String, String), u32>>> = StdMutex::new(None);
static SHARED_CONTEXTS: StdMutex<Option<HashMap<String, u32>>> = StdMutex::new(None);
// Chain type of the last wallet used, for the calls that take no config. The
// 5.3 library read its process-wide chain type the same way.
static LAST_CHAIN_TYPE: StdMutex<Option<ChainTypes>> = StdMutex::new(None);

fn chain_key(chain_type: ChainTypes) -> String {
    format!("{:?}", chain_type)
}

fn new_context(chain_type: ChainTypes) -> Result<u32, Error> {
    allocate_new_context(chain_type, None, None)
        .map_err(|e| Error::GenericError(format!("Unable to allocate a wallet context, {}", e)))
}

fn wallet_context(config: &WalletConfig) -> Result<u32, Error> {
    *LAST_CHAIN_TYPE.lock().unwrap() = Some(config.chain_type);
    let key = (config.data_file_dir.clone(), chain_key(config.chain_type));
    let mut contexts = WALLET_CONTEXTS.lock().unwrap();
    let contexts = contexts.get_or_insert_with(HashMap::new);
    if let Some(context_id) = contexts.get(&key) {
        return Ok(*context_id);
    }
    let context_id = new_context(config.chain_type)?;
    contexts.insert(key, context_id);
    Ok(context_id)
}

fn shared_context(chain_type: ChainTypes) -> Result<u32, Error> {
    let mut contexts = SHARED_CONTEXTS.lock().unwrap();
    let contexts = contexts.get_or_insert_with(HashMap::new);
    if let Some(context_id) = contexts.get(&chain_key(chain_type)) {
        return Ok(*context_id);
    }
    let context_id = new_context(chain_type)?;
    contexts.insert(chain_key(chain_type), context_id);
    Ok(context_id)
}

/// A context for calls that get no config, on the chain of the last wallet
/// used, or mainnet.
fn default_context() -> Result<u32, Error> {
    let chain_type = LAST_CHAIN_TYPE.lock().unwrap().unwrap_or(ChainTypes::Mainnet);
    shared_context(chain_type)
}

fn new_secp() -> Result<Secp256k1, Error> {
    Secp256k1::with_caps(ContextFlag::Commit)
        .map_err(|e| Error::GenericError(format!("Unable to create a secp context, {}", e)))
}

fn wallet_context_id(wallet: &Wallet) -> Result<u32, Error> {
    let mut w_lock = wallet.lock();
    let lc = w_lock.lc_provider()?;
    Ok(lc.get_context_id())
}

fn owner_api(wallet: &Wallet) -> Result<Owner<DefaultLCProvider<'static, HTTPNodeClient, ExtKeychain>, HTTPNodeClient, ExtKeychain>, Error> {
    // No Tor configuration: Stack Wallet runs its own Tor, so the wallet never
    // starts Arti. Sends to onion addresses fail instead.
    Owner::new(wallet_context_id(wallet)?, wallet.clone(), None)
}

#[macro_use] extern crate log;
extern crate android_logger;

use log::Level;
use android_logger::Config as AndroidConfig;

/*
    Create a new wallet
*/

#[no_mangle]
pub unsafe extern "C" fn mwc_wallet_init(
    config: *const c_char,
    mnemonic: *const c_char,
    password: *const c_char,
    name: *const c_char
) -> *const c_char {

    let result = match _wallet_init(config, mnemonic, password, name) {
        Ok(created) => {
            created
        }, Err(e ) => {
            let error_msg = format!("Error {}", &e.to_string());
            let error_msg_ptr = CString::new(error_msg).unwrap();
            let ptr = error_msg_ptr.as_ptr(); // Get a pointer to the underlaying memory for s
            std::mem::forget(error_msg_ptr);
            ptr
        }
    };
    result
}

#[no_mangle]
pub unsafe extern "C" fn mwc_get_mnemonic() -> *const c_char {
    let result = match _get_mnemonic() {
        Ok(phrase) => {
            phrase
        }, Err(e ) => {
            let error_msg = format!("Error {}", &e.to_string());
            let error_msg_ptr = CString::new(error_msg).unwrap();
            let ptr = error_msg_ptr.as_ptr(); // Get a pointer to the underlaying memory for s
            std::mem::forget(error_msg_ptr);
            ptr
        }
    };
    result
}


fn _get_mnemonic() -> Result<*const c_char, mnemonic::Error> {
    let mut wallet_phrase = "".to_string();
    match mnemonic() {
        Ok(phrase) => {
            wallet_phrase.push_str(&phrase);
        },Err(e) => {
            return Err(e);
        }
    }
    let s = CString::new(wallet_phrase).unwrap();
    let p = s.as_ptr(); // Get a pointer to the underlaying memory for s
    std::mem::forget(s); // Give up the responsibility of cleaning up/freeing s
    Ok(p)
}

fn _wallet_init(
    config: *const c_char,
    mnemonic: *const c_char,
    password: *const c_char,
    name: *const c_char
) -> Result<*const c_char, Error> {

    let config = unsafe { CStr::from_ptr(config) };
    let mnemonic = unsafe { CStr::from_ptr(mnemonic) };
    let password = unsafe { CStr::from_ptr(password) };
    let name = unsafe { CStr::from_ptr(name) };

    let str_password = match password.to_str() {
        Ok(str_pass) => {str_pass}, Err(e) => {return Err(
            Error::GenericError(format!("{}", e.to_string()))
        )}
    };

    let str_config = match config.to_str() {
        Ok(str_conf) => {str_conf}, Err(e) => {return Err(
            Error::GenericError(format!("{}", e.to_string()))
        )}
    };

    let phrase = match mnemonic.to_str() {
        Ok(str_phrase) => {str_phrase}, Err(e) => {return Err(
            Error::GenericError(format!("{}", e.to_string()))
        )}
    };

    let str_name = match name.to_str() {
        Ok(str_name) => {str_name}, Err(e) => {return Err(
            Error::GenericError(format!("{}", e.to_string()))
        )}
    };

    let mut create_msg = "".to_string();
    match create_wallet(str_config, phrase, str_password, str_name) {
        Ok(_) => {
            create_msg.push_str("");
        },Err(e) => {
            return Err(e);
        }
    }
    let s = CString::new(create_msg).unwrap();
    let p = s.as_ptr(); // Get a pointer to the underlaying memory for s
    std::mem::forget(s); // Give up the responsibility of cleaning up/freeing s
    Ok(p)
}


#[no_mangle]
pub unsafe extern "C"  fn mwc_rust_open_wallet(
    config: *const c_char,
    password: *const c_char,
) -> *const c_char {
    install_panic_hook();
    //init_logger();
    let result = match _open_wallet(
        config,
        password
    ) {
        Ok(wallet) => {
            wallet
        }, Err(e ) => {
            let error_msg = format!("Error {}", &e.to_string());
            let error_msg_ptr = CString::new(error_msg).unwrap();
            error_msg_ptr.into_raw()
        }
    };
    result
}

fn _open_wallet(
    config: *const c_char,
    password: *const c_char,
) -> Result<*const c_char, Error> {
    let c_conf = unsafe { CStr::from_ptr(config) };
    let c_password = unsafe { CStr::from_ptr(password) };

    let str_config = c_conf.to_str().unwrap();
    let str_password = c_password.to_str().unwrap();

    let mut result = String::from("");
    match open_wallet(&str_config, str_password) {
        Ok(res) => {
            let wlt = res.0;
            let sek_key = res.1;
            let wallet_int = Box::into_raw(Box::new(wlt)) as u64;
            let wallet_data = (wallet_int, sek_key);
            let wallet_ptr = serde_json::to_string(&wallet_data).unwrap();
            result.push_str(&wallet_ptr);
        }
        Err(err) => {
            return Err(err);
        }
    };

    let s = CString::new(result).unwrap();
    Ok(s.into_raw())
}


/*
    Get wallet info
    This contains wallet balances
*/
#[no_mangle]
pub unsafe extern "C"  fn mwc_rust_wallet_balances(
    wallet: *const c_char,
    refresh: *const c_char,
    min_confirmations: *const c_char,
) -> *const c_char {
    let wallet_ptr = CStr::from_ptr(wallet);
    let c_refresh = CStr::from_ptr(refresh);
    let minimum_confirmations = CStr::from_ptr(min_confirmations);
    let minimum_confirmations: u64 = minimum_confirmations.to_str().unwrap().to_string().parse().unwrap();

    let refresh_from_node: u64 = c_refresh.to_str().unwrap().to_string().parse().unwrap();
    let refresh = match refresh_from_node {
        0 => false,
        _=> true
    };

    let wallet_data = wallet_ptr.to_str().unwrap();
    let tuple_wallet_data: (u64, Option<SecretKey>) = serde_json::from_str(wallet_data).unwrap();
    let wlt = tuple_wallet_data.0;
    let sek_key = tuple_wallet_data.1;

    ensure_wallet!(wlt, wallet);

    let result = match _wallet_balances(
        wallet,
        sek_key,
        refresh,
        minimum_confirmations
    ) {
        Ok(balances) => {
            balances
        }, Err(e ) => {
            let error_msg = format!("Error {}", &e.to_string());
            let error_msg_ptr = CString::new(error_msg).unwrap();
            let ptr = error_msg_ptr.as_ptr(); // Get a pointer to the underlaying memory for s
            std::mem::forget(error_msg_ptr);
            ptr
        }
    };
    result
}

fn _wallet_balances(
    wallet: &Wallet,
    keychain_mask: Option<SecretKey>,
    refresh: bool,
    min_confirmations: u64,
) -> Result<*const c_char, Error> {
    let mut wallet_info = "".to_string();
    match get_wallet_info(
        &wallet,
        keychain_mask,
        refresh,
        min_confirmations
    ) {
        Ok(info) => {
            let str_wallet_info = serde_json::to_string(&info).unwrap();
            wallet_info.push_str(&str_wallet_info);
        },Err(e) => {
            return Err(e);
        }
    }
    let s = CString::new(wallet_info).unwrap();
    let p = s.as_ptr(); // Get a pointer to the underlaying memory for s
    std::mem::forget(s); // Give up the responsibility of cleaning up/freeing s
    Ok(p)
}



#[no_mangle]
pub unsafe extern "C"  fn mwc_rust_recover_from_mnemonic(
    config: *const c_char,
    password: *const c_char,
    mnemonic: *const c_char,
    name: *const c_char
) -> *const c_char {

    let result = match _recover_from_mnemonic(
        config,
        password,
        mnemonic,
        name
    ) {
        Ok(recovered) => {
            recovered
        }, Err(e ) => {
            let error_msg = format!("Error {}", &e.to_string());
            let error_msg_ptr = CString::new(error_msg).unwrap();
            let ptr = error_msg_ptr.as_ptr(); // Get a pointer to the underlaying memory for s
            std::mem::forget(error_msg_ptr);
            ptr
        }
    };
    result
}

fn _recover_from_mnemonic(
    config: *const c_char,
    password: *const c_char,
    mnemonic: *const c_char,
    name: *const c_char
) -> Result<*const c_char, Error> {
    let c_conf = unsafe { CStr::from_ptr(config) };
    let c_password = unsafe { CStr::from_ptr(password) };
    let c_mnemonic = unsafe { CStr::from_ptr(mnemonic) };
    let c_name = unsafe { CStr::from_ptr(name) };

    let input_conf = c_conf.to_str().unwrap();
    let str_password = c_password.to_str().unwrap();
    let wallet_config = match Config::from_str(&input_conf.to_string()) {
        Ok(config) => {
            config
        }, Err(err) => {
            return Err(Error::GenericError(format!(
                "Wallet config error : {}",
                err.to_string()
            )))
        }
    };
    let phrase = c_mnemonic.to_str().unwrap();
    let name = c_name.to_str().unwrap();

    let mut recover_response = "".to_string();
    match recover_from_mnemonic(phrase, str_password, &wallet_config, name) {
        Ok(_)=> {
            recover_response.push_str("recovered");
        },
        Err(e)=> {
            return Err(e);
        }
    }
    let s = CString::new(recover_response).unwrap();
    let p = s.as_ptr(); // Get a pointer to the underlaying memory for s
    std::mem::forget(s); // Give up the responsibility of cleaning up/freeing s
    Ok(p)
}

#[no_mangle]
pub unsafe extern "C" fn mwc_rust_wallet_scan_outputs(
    wallet: *const c_char,
    start_height: *const c_char,
    number_of_blocks: *const c_char,
) -> *const c_char {
    install_panic_hook();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let wallet_ptr = CStr::from_ptr(wallet);
        let c_start_height = CStr::from_ptr(start_height);
        let c_number_of_blocks = CStr::from_ptr(number_of_blocks);
        let start_height: u64 = c_start_height.to_str().unwrap().to_string().parse().unwrap();
        let number_of_blocks: u64 = c_number_of_blocks.to_str().unwrap().to_string().parse().unwrap();

        let wallet_data = wallet_ptr.to_str().unwrap();
        let tuple_wallet_data: (u64, Option<SecretKey>) = serde_json::from_str(wallet_data).unwrap();
        let wlt = tuple_wallet_data.0;
        let sek_key = tuple_wallet_data.1;

        ensure_wallet!(wlt, wallet);

        match _wallet_scan_outputs(
            wallet,
            sek_key,
            start_height,
            number_of_blocks
        ) {
            Ok(scan) => scan,
            Err(e) => {
                let error_msg = format!("Error {}", &e.to_string());
                let error_msg_ptr = CString::new(error_msg).unwrap();
                let ptr = error_msg_ptr.as_ptr();
                std::mem::forget(error_msg_ptr);
                ptr
            }
        }
    }));
    match result {
        Ok(ptr) => ptr,
        Err(_) => {
            let error_msg = CString::new(
                "Error scanOutputs panicked; see flutter_libmwc-panic.log",
            )
            .unwrap();
            let ptr = error_msg.as_ptr();
            std::mem::forget(error_msg);
            ptr
        }
    }
}

fn _wallet_scan_outputs(
    wallet: &Wallet,
    keychain_mask: Option<SecretKey>,
    start_height: u64,
    number_of_blocks: u64
) -> Result<*const c_char, Error> {
    let mut scan_result = String::from("");
    match wallet_scan_outputs(
        &wallet,
        keychain_mask,
        Some(start_height),
        Some(number_of_blocks)
    ) {
        Ok(scan) => {
            scan_result.push_str(&scan);
        },
        Err(err) => {
            return Err(err);
        },
    }

    let s = CString::new(scan_result).unwrap();
    let p = s.as_ptr(); // Get a pointer to the underlaying memory for s
    std::mem::forget(s); // Give up the responsibility of cleaning up/freeing s
    Ok(p)
}

#[no_mangle]
pub unsafe extern "C" fn mwc_rust_create_tx(
    wallet: *const c_char,
    amount: *const c_char,
    to_address: *const c_char,
    secret_key_index: *const c_char,
    mwcmqs_config: *const c_char,
    confirmations: *const c_char,
    note: *const c_char
) -> *const c_char {

    let wallet_data = CStr::from_ptr(wallet).to_str().unwrap();
    let min_confirmations: u64 = CStr::from_ptr(confirmations).to_str().unwrap().to_string().parse().unwrap();
    let amount: u64 = CStr::from_ptr(amount).to_str().unwrap().to_string().parse().unwrap();
    let address = CStr::from_ptr(to_address).to_str().unwrap();
    let note = CStr::from_ptr(note).to_str().unwrap();
    let key_index: u32 = CStr::from_ptr(secret_key_index).to_str().unwrap().parse().unwrap();
    let mwcmqs_config = CStr::from_ptr(mwcmqs_config).to_str().unwrap();

    let tuple_wallet_data: (u64, Option<SecretKey>) = serde_json::from_str(wallet_data).unwrap();

    let wlt = tuple_wallet_data.0;
    let sek_key = tuple_wallet_data.1;
    ensure_wallet!(wlt, wallet);
    let result = match _create_tx(
        wallet,
        sek_key,
        amount,
        address,
        key_index,
        mwcmqs_config,
        min_confirmations,
        note
    ) {
        Ok(slate) => {
            slate
        }, Err(e ) => {
            let error_msg = format!("Error {}", &e.to_string());
            let error_msg_ptr = CString::new(error_msg).unwrap();
            let ptr = error_msg_ptr.as_ptr(); // Get a pointer to the underlaying memory for s
            std::mem::forget(error_msg_ptr);
            ptr
        }
    };
    result

}

fn _create_tx(
    wallet: &Wallet,
    keychain_mask: Option<SecretKey>,
    amount: u64,
    address: &str,
    _secret_key_index: u32,
    mwcmqs_config: &str,
    minimum_confirmations: u64,
    note: &str
) -> Result<*const c_char, Error> {
    let  mut message = String::from("");
    match tx_create(
        &wallet,
        keychain_mask.clone(),
        amount,
        minimum_confirmations,
        false,
        mwcmqs_config,
        address,
        note) {
        Ok(slate) => {
            let empty_json = format!(r#"{{"slate_msg": ""}}"#);
            let create_response = (&slate, &empty_json);
            let str_create_response = serde_json::to_string(&create_response).unwrap();
            message.push_str(&str_create_response);
        },
        Err(e) => {
            message.push_str(&e.to_string());
            return Err(e);
        }
    }

    let s = CString::new(message).unwrap();
    let p = s.as_ptr(); // Get a pointer to the underlaying memory for s
    std::mem::forget(s); // Give up the responsibility of cleaning up/freeing s
    Ok(p)


}

#[no_mangle]
pub unsafe extern "C" fn mwc_rust_txs_get(
    wallet: *const c_char,
    refresh_from_node: *const c_char,
) -> *const c_char {
    let c_wallet = CStr::from_ptr(wallet);
    let c_refresh_from_node = CStr::from_ptr(refresh_from_node);
    let refresh_from_node: u64 = c_refresh_from_node.to_str().unwrap().to_string().parse().unwrap();
    let refresh = match refresh_from_node {
        0 => false,
        _=> true
    };

    let wallet_data = c_wallet.to_str().unwrap();
    let tuple_wallet_data: (u64, Option<SecretKey>) = serde_json::from_str(wallet_data).unwrap();
    let wlt = tuple_wallet_data.0;
    let sek_key = tuple_wallet_data.1;

    ensure_wallet!(wlt, wallet);

    let result = match _txs_get(
        wallet,
        sek_key,
        refresh,
    ) {
        Ok(txs) => {
            txs
        }, Err(e ) => {
            let error_msg = format!("Error {}", &e.to_string());
            let error_msg_ptr = CString::new(error_msg).unwrap();
            let ptr = error_msg_ptr.as_ptr(); // Get a pointer to the underlaying memory for s
            std::mem::forget(error_msg_ptr);
            ptr
        }
    };
    result
}

fn _txs_get(
    wallet: &Wallet,
    keychain_mask: Option<SecretKey>,
    refresh_from_node: bool,
) -> Result<*const c_char, Error> {
    let mut txs_result = "".to_string();
    match txs_get(
        wallet,
        keychain_mask,
        refresh_from_node
    ) {
        Ok(txs) => {
            txs_result.push_str(&txs);
        },
        Err(err) => {
            return Err(err);
        },
    }

    let s = CString::new(txs_result).unwrap();
    let p = s.as_ptr(); // Get a pointer to the underlaying memory for s
    std::mem::forget(s); // Give up the responsibility of cleaning up/freeing s
    Ok(p)
}

#[no_mangle]
pub unsafe extern "C" fn mwc_rust_tx_cancel(
    wallet: *const c_char,
    tx_id: *const c_char,
) -> *const c_char {

    let wallet_ptr = CStr::from_ptr(wallet);
    let tx_id = CStr::from_ptr(tx_id);
    let tx_id = tx_id.to_str().unwrap();
    let uuid = Uuid::parse_str(tx_id).map_err(|e| MWCWalletControllerError::GenericError(e.to_string())).unwrap();

    let wallet_data = wallet_ptr.to_str().unwrap();
    let tuple_wallet_data: (u64, Option<SecretKey>) = serde_json::from_str(wallet_data).unwrap();
    let wlt = tuple_wallet_data.0;
    let sek_key = tuple_wallet_data.1;

    ensure_wallet!(wlt, wallet);

    let result = match _tx_cancel(
        wallet,
        sek_key,
        uuid,
    ) {
        Ok(cancelled) => {
            cancelled
        }, Err(e ) => {
            let error_msg = format!("Error {}", &e.to_string());
            let error_msg_ptr = CString::new(error_msg).unwrap();
            let ptr = error_msg_ptr.as_ptr(); // Get a pointer to the underlaying memory for s
            std::mem::forget(error_msg_ptr);
            ptr
        }
    };
    result
}

fn _tx_cancel(
    wallet: &Wallet,
    keychain_mask: Option<SecretKey>,
    tx_id: Uuid,
) -> Result<*const c_char, Error>{
    let mut cancel_msg = "".to_string();
    match  tx_cancel(wallet, keychain_mask, tx_id) {
        Ok(_) => {
            cancel_msg.push_str("");
        },Err(err) => {
            return Err(err);
        }
    }
    let s = CString::new(cancel_msg).unwrap();
    let p = s.as_ptr(); // Get a pointer to the underlaying memory for s
    std::mem::forget(s); // Give up the responsibility of cleaning up/freeing s
    Ok(p)
}

#[no_mangle]
pub unsafe extern "C" fn mwc_rust_get_chain_height(
    config: *const c_char,
) -> *const c_char {
    install_panic_hook();
    let result = match _get_chain_height(
        config
    ) {
        Ok(chain_height) => {
            chain_height
        }, Err(e ) => {
            let error_msg = format!("Error {}", &e.to_string());
            let error_msg_ptr = CString::new(error_msg).unwrap();
            let ptr = error_msg_ptr.as_ptr(); // Get a pointer to the underlaying memory for s
            std::mem::forget(error_msg_ptr);
            ptr
        }
    };
    result
}

fn _get_chain_height(config: *const c_char) -> Result<*const c_char, Error> {
    let c_config = unsafe { CStr::from_ptr(config) };
    let str_config = c_config.to_str().unwrap();
    let mut chain_height = "".to_string();
    match get_chain_height(&str_config) {
        Ok(chain_tip) => {
            chain_height.push_str(&chain_tip.to_string());
        },
        Err(e) => {
            debug!("CHAIN_HEIGHT_ERROR {}", e.to_string());
            return Err(e);
        },
    }
    let s = CString::new(chain_height).unwrap();
    let p = s.as_ptr(); // Get a pointer to the underlaying memory for s
    std::mem::forget(s); // Give up the responsibility of cleaning up/freeing s
    Ok(p)
}

pub fn _init_logs(config: &str) -> Result<*const c_char, Error> {
    let config = match Config::from_str(&config.to_string()) {
        Ok(config) => config,
        Err(_e) => {
            return Err(Error::GenericError(format!(
                "{}",
                "Unable to get mwc wallet config"
            )))
        }
    };

    // Upstream mwc_util::init_logger does not guard log4rs::init_config against
    // re-entry; calling it twice panics with SetLoggerError and aborts across
    // the FFI boundary. Wrap in Once so repeat calls (hot reload, parallel
    // wallet opens, etc.) are no-ops at the Rust layer.
    MWC_LOGGER_INIT.call_once(|| {
        let log = LoggingConfig {
            file_log_level: Level::Trace,
            log_file_path: format!("{}/mwc-wallet.log", config.wallet_dir),
            ..LoggingConfig::default()
        };
        let _ = mwc_wallet_init_logger(Some(&log), None);
    });
    let success_msg = CString::new("Logger initialized successfully").unwrap();
    Ok(success_msg.into_raw())
}

#[no_mangle]
pub unsafe extern "C" fn mwc_rust_init_logs(config: *const c_char) -> *const c_char {
    // Convert C string to Rust string
    let c_conf = CStr::from_ptr(config);
    let wallet_dir_str = match c_conf.to_str() {
        Ok(s) => s,
        Err(_) => {
            let err_msg = CString::new("Failed to parse config string").unwrap();
            return err_msg.into_raw();
        }
    };
    let _ =_init_logs(wallet_dir_str);
    println!("Logger initialized successfully");
    let success_msg = CString::new("Logger initialized successfully").unwrap();
    success_msg.into_raw()
}

#[no_mangle]
pub unsafe extern "C" fn mwc_rust_delete_wallet(
    _wallet: *const c_char,
    config: *const c_char,
) -> *const c_char  {
    let c_conf = CStr::from_ptr(config);
    let _config = Config::from_str(c_conf.to_str().unwrap()).unwrap(); // TODO handle error here

    let result = match _delete_wallet(
        _config,
    ) {
        Ok(deleted) => {
            deleted
        }, Err(err) => {
            let error_msg = format!("Error deleting wallet from _delete_wallet in rust_delete_wallet {}", &err.to_string());
            let error_msg_ptr = CString::new(error_msg).unwrap();
            let ptr = error_msg_ptr.as_ptr(); // Get a pointer to the underlaying memory for s
            std::mem::forget(error_msg_ptr);
            ptr
        }
    };
    result
}

fn _delete_wallet(
    config: Config,
) -> Result<*const c_char, Error> {
    let mut delete_result = String::from("");
    match delete_wallet(config) {
        Ok(deleted) => {
            delete_result.push_str(&deleted);
        },
        Err(err) => {
            return Err(err);
        },
    }
    let s = CString::new(delete_result).unwrap();
    let p = s.as_ptr(); // Get a pointer to the underlaying memory for s
    std::mem::forget(s); // Give up the responsibility of cleaning up/freeing s
    Ok(p)

}

#[no_mangle]
pub unsafe extern "C" fn mwc_rust_tx_send_http(
    wallet: *const c_char,
    selection_strategy_is_use_all: *const c_char,
    minimum_confirmations: *const c_char,
    message: *const c_char,
    amount: *const c_char,
    address: *const c_char,
) -> *const c_char  {
    let c_wallet = CStr::from_ptr(wallet);
    let c_strategy_is_use_all = CStr::from_ptr(selection_strategy_is_use_all);
    let strategy_is_use_all: u64 = c_strategy_is_use_all.to_str().unwrap().to_string().parse().unwrap();
    let strategy_use_all = match strategy_is_use_all {
        0 => false,
        _=> true
    };
    let c_minimum_confirmations = CStr::from_ptr(minimum_confirmations);
    let minimum_confirmations: u64 = c_minimum_confirmations.to_str().unwrap().to_string().parse().unwrap();
    let c_message = CStr::from_ptr(message);
    let str_message = c_message.to_str().unwrap();
    let c_amount = CStr::from_ptr(amount);
    let amount: u64 = c_amount.to_str().unwrap().to_string().parse().unwrap();
    let c_address = CStr::from_ptr(address);
    let str_address = c_address.to_str().unwrap();

    let wallet_data = c_wallet.to_str().unwrap();
    let tuple_wallet_data: (u64, Option<SecretKey>) = serde_json::from_str(wallet_data).unwrap();
    let wlt = tuple_wallet_data.0;
    let sek_key = tuple_wallet_data.1;
    ensure_wallet!(wlt, wallet);

    let result = match _tx_send_http(
        wallet,
        sek_key,
        strategy_use_all,
        minimum_confirmations,
        str_message,
        amount,
        str_address
    ) {
        Ok(tx_data) => {
            tx_data
        }, Err(err ) => {
            let error_msg = format!("Error {}", &err.to_string());
            let error_msg_ptr = CString::new(error_msg).unwrap();
            let ptr = error_msg_ptr.as_ptr(); // Get a pointer to the underlaying memory for s
            std::mem::forget(error_msg_ptr);
            ptr
        }
    };
    result
}

fn _tx_send_http(
    wallet: &Wallet,
    keychain_mask: Option<SecretKey>,
    selection_strategy_is_use_all: bool,
    minimum_confirmations: u64,
    message: &str,
    amount: u64,
    address: &str
) -> Result<*const c_char, Error> {
    let mut send_result = String::from("");
    match tx_send_http(
        wallet,
        keychain_mask,
        selection_strategy_is_use_all,
        minimum_confirmations,
        message,
        amount,
        address
    ) {
        Ok(sent) => {
            let empty_json = format!(r#"{{"slate_msg": ""}}"#);
            let create_response = (&sent, &empty_json);
            let str_create_response = serde_json::to_string(&create_response).unwrap();
            send_result.push_str(&str_create_response);
        },
        Err(err) => {
            return Err(err);
        },
    }
    let s = CString::new(send_result).unwrap();
    let p = s.as_ptr(); // Get a pointer to the underlaying memory for s
    std::mem::forget(s); // Give up the responsibility of cleaning up/freeing s
    Ok(p)
}

#[no_mangle]
pub unsafe extern "C" fn mwc_rust_get_wallet_address(
    wallet: *const c_char,
    index: *const c_char,
) -> *const c_char {
    let wallet_ptr = CStr::from_ptr(wallet);
    let index = CStr::from_ptr(index);
    let index: u32 = index.to_str().unwrap().to_string().parse().unwrap();

    let wallet_data = wallet_ptr.to_str().unwrap();
    let tuple_wallet_data: (u64, Option<SecretKey>) = serde_json::from_str(wallet_data).unwrap();
    let wlt = tuple_wallet_data.0;
    let sek_key = tuple_wallet_data.1;

    ensure_wallet!(wlt, wallet);
    let result = match _get_wallet_address(
        wallet,
        sek_key,
        index,
    ) {
        Ok(address) => {
            address
        }, Err(e ) => {
            let error_msg = format!("Error {}", &e.to_string());
            let error_msg_ptr = CString::new(error_msg).unwrap();
            let ptr = error_msg_ptr.as_ptr(); // Get a pointer to the underlaying memory for s
            std::mem::forget(error_msg_ptr);
            ptr
        }
    };
    result
}

fn _get_wallet_address(
    wallet: &Wallet,
    keychain_mask: Option<SecretKey>,
    index: u32,
) -> Result<*const c_char, Error> {
    let address = get_wallet_address(&wallet, keychain_mask, index);
    let s = CString::new(address).unwrap();
    let p = s.as_ptr(); // Get a pointer to the underlaying memory for s
    std::mem::forget(s); // Give up the responsibility of cleaning up/freeing s
    Ok(p)
}

pub fn get_wallet_address(
    wallet: &Wallet,
    keychain_mask: Option<SecretKey>,
    _index: u32,
) -> String {
    let address = || -> Result<String, Error> {
        let api = owner_api(wallet)?;
        let address = api.get_mqs_address(keychain_mask.as_ref())?;
        let secp = new_secp()?;
        let public_proof_address =
            proofaddress::ProvableAddress::from_pub_key(&secp, api.context_id, &address)?;
        Ok(format!("mwcmqs://{}", public_proof_address.public_key))
    };
    address().unwrap()
}

#[no_mangle]
pub unsafe extern "C" fn mwc_rust_validate_address(
    address: *const c_char,
) -> *const c_char {
    let address = unsafe { CStr::from_ptr(address) };
    let str_address = address.to_str().unwrap();
    let validate = validate_address(str_address);
    let return_value = match validate {
        true => 1,
        false => 0
    };

    let s = CString::new(return_value.to_string()).unwrap();
    let p = s.as_ptr(); // Get a pointer to the underlaying memory for s
    std::mem::forget(s); // Give up the responsibility of cleaning up/freeing s
    p
}

#[no_mangle]
pub unsafe extern "C" fn mwc_rust_get_tx_fees(
    wallet: *const c_char,
    c_amount: *const c_char,
    min_confirmations: *const c_char,
) -> *const c_char {
    let minimum_confirmations = CStr::from_ptr(min_confirmations);
    let minimum_confirmations: u64 = minimum_confirmations.to_str().unwrap().to_string().parse().unwrap();
    let wallet_ptr = CStr::from_ptr(wallet);

    let amount = CStr::from_ptr(c_amount);
    let amount: u64 = amount.to_str().unwrap().to_string().parse().unwrap();

    let wallet_data = wallet_ptr.to_str().unwrap();
    let tuple_wallet_data: (u64, Option<SecretKey>) = serde_json::from_str(wallet_data).unwrap();
    let wlt = tuple_wallet_data.0;
    let sek_key = tuple_wallet_data.1;

    ensure_wallet!(wlt, wallet);

    let result = match _get_tx_fees(
        &wallet,
        sek_key,
        amount,
        minimum_confirmations,
    ) {
        Ok(fees) => {
            fees
        }, Err(e ) => {
            let error_msg = format!("Error {}", &e.to_string());
            let error_msg_ptr = CString::new(error_msg).unwrap();
            let ptr = error_msg_ptr.as_ptr(); // Get a pointer to the underlaying memory for s
            std::mem::forget(error_msg_ptr);
            ptr
        }
    };
    result
}

fn _get_tx_fees(
    wallet: &Wallet,
    keychain_mask: Option<SecretKey>,
    amount: u64,
    minimum_confirmations: u64,
) -> Result<*const c_char, Error> {
    let mut fees_data = "".to_string();
    match tx_strategies(wallet, keychain_mask, amount, minimum_confirmations) {
        Ok(fees) => {
            fees_data.push_str(&fees);
        }, Err(e) => {
            return Err(e);
        }
    }
    let s = CString::new(fees_data).unwrap();
    let p = s.as_ptr(); // Get a pointer to the underlaying memory for s
    std::mem::forget(s); // Give up the responsibility of cleaning up/freeing s
    Ok(p)
}

pub fn create_wallet(config: &str, phrase: &str, password: &str, name: &str) -> Result<String, Error> {
    let wallet_pass = ZeroingString::from(password);
    let wallet_config = match Config::from_str(&config) {
        Ok(config) => {
            config
        }, Err(e) => {
            return  Err(Error::GenericError(format!(
                "Error getting wallet config: {}",
                e.to_string()
            )));
        }
    };

    let wallet = match get_wallet(&wallet_config) {
        Ok(wllet) => {
            wllet
        }
        Err(e) => {
            return  Err(e);
        }
    };
    let mut wallet_lock = wallet.lock();
    let lc = match wallet_lock.lc_provider() {
        Ok(wallet_lc) => {
            wallet_lc
        }
        Err(e) => {
            return  Err(e);
        }
    };
    let rec_phrase = ZeroingString::from(phrase);
    let result = match lc.create_wallet(
        Some(name),
        Some(rec_phrase),
        32,
        wallet_pass,
        None,
        false,
    ) {
        Ok(_) => {
            "".to_string()
        },
        Err(e) => {
            e.to_string()
        },
    };
    Ok(result)
}

pub fn get_wallet_secret_key_pair(
    wallet: &Wallet, keychain_mask: Option<SecretKey>, index: u32
) -> Result<(DalekSecretKey, DalekPublicKey), Error>{
    let secp = new_secp()?;
    wallet_lock!(wallet, w);

    let k = w.keychain(&secp, keychain_mask.as_ref())?;
    let sec_key = proofaddress::payment_proof_address_dalek_secret(
        &secp, w.get_context_id(), &k, index
    )?;
    let pub_key = sec_key.verifying_key();
    Ok((sec_key, pub_key))
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct WalletInfoFormatted {
    pub last_confirmed_height: u64,
    pub minimum_confirmations: u64,
    pub total: f64,
    pub amount_awaiting_finalization: f64,
    pub amount_awaiting_confirmation: f64,
    pub amount_immature: f64,
    pub amount_currently_spendable: f64,
    pub amount_locked: f64,
}

/*
    Get wallet info
    This contains wallet balances
*/
pub fn get_wallet_info(
    wallet: &Wallet,
    keychain_mask: Option<SecretKey>,
    refresh_from_node: bool,
    min_confirmations: u64
) -> Result<WalletInfoFormatted, Error> {
    let api = owner_api(wallet)?;

    match api.retrieve_summary_info(keychain_mask.as_ref(), refresh_from_node, min_confirmations) {
        Ok((_, wallet_summary)) => {
            Ok(WalletInfoFormatted {
                last_confirmed_height: wallet_summary.last_confirmed_height,
                minimum_confirmations: wallet_summary.minimum_confirmations,
                total: nano_to_deci(wallet_summary.total),
                amount_awaiting_finalization: nano_to_deci(wallet_summary.amount_awaiting_finalization),
                amount_awaiting_confirmation: nano_to_deci(wallet_summary.amount_awaiting_confirmation),
                amount_immature: nano_to_deci(wallet_summary.amount_immature),
                amount_currently_spendable: nano_to_deci(wallet_summary.amount_currently_spendable),
                amount_locked: nano_to_deci(wallet_summary.amount_locked)
            })
        }, Err(e) => {
            return  Err(e);
        }
    }

}

/*
    Recover wallet from mnemonic
*/
pub fn recover_from_mnemonic(mnemonic: &str, password: &str, config: &Config, name: &str) -> Result<(), Error> {
    let wallet = match get_wallet(&config) {
        Ok(conf) => {
            conf
        }
        Err(e) => {
            return  Err(e);
        }
    };
    let mut w_lock = wallet.lock();
    let lc = match w_lock.lc_provider() {
        Ok(wallet_lc) => {
            wallet_lc
        }
        Err(e) => {
            return  Err(e);
        }
    };

    //First check if wallet seed directory exists, if not create
    if let Ok(exists_wallet_seed) = lc.wallet_exists(None, None) {
        return if exists_wallet_seed {
            match lc.recover_from_mnemonic(
                ZeroingString::from(mnemonic), ZeroingString::from(password), None
            ) {
                Ok(_) => {
                    Ok(())
                }
                Err(e) => {
                    Err(e)
                }
            }
        } else {
            match lc.create_wallet(
                Some(&name),
                Some(ZeroingString::from(mnemonic)),
                32,
                ZeroingString::from(password),
                None,
                false,
            ) {
                Ok(_) => {
                    Ok(())
                }
                Err(e) => {
                    Err(e)
                }
            }
        }
    }
    Ok(())
}

/*
    Create a new wallet seed
*/
pub fn mnemonic() -> Result<String, mnemonic::Error> {
    let seed = create_seed(32);
    match mnemonic::from_entropy(&seed) {
        Ok(mnemonic_str) => {
            Ok(mnemonic_str.to_string())
        }, Err(e) => {
            return  Err(e);
        }
    }
}

fn create_seed(seed_length: u64) -> Zeroizing<Vec<u8>> {
    let mut seed = Zeroizing::new(vec![0u8; seed_length as usize]);
    rand::rng().fill(&mut seed[..]);
    seed
}

/*
    Get wallet that will be used for calls to mwc wallet
*/
fn get_wallet(config: &Config) -> Result<Wallet, Error> {
    let wallet_config = match create_wallet_config(config.clone()) {
        Ok(conf) => {
            conf
        } Err(e) => {
            return Err(e);
        }
    };
    tighten_legacy_wallet_permissions(&wallet_config.data_file_dir);
    let context_id = wallet_context(&wallet_config)?;
    let node_api_secret = node_api_secret(&wallet_config)?;
    let node_client = HTTPNodeClient::new(context_id, vec![wallet_config.check_node_api_http_addr.clone()], node_api_secret)
        .map_err(|e| Error::ClientCallback(format!("{}", e)))?;
    let wallet =  match inst_wallet::<
        DefaultLCProvider<HTTPNodeClient, ExtKeychain>,
        HTTPNodeClient,
        ExtKeychain,
    >(context_id, wallet_config.clone(), node_client) {
        Ok(wallet_inst) => {
            wallet_inst
        }
        Err(e) => {
            return  Err(e);
        }
    };
    return Ok(wallet);
}
/*
    New wallet instance
*/
fn inst_wallet<L, C, K>(
    context_id: u32,
    config: WalletConfig,
    node_client: C,
) -> Result<Arc<Mutex<Box<dyn WalletInst<'static, L, C, K>>>>, Error>
    where
        DefaultWalletImpl<'static, C>: WalletInst<'static, L, C, K>,
        L: WalletLCProvider<'static, C, K>,
        C: NodeClient + 'static,
        K: Keychain + 'static,
{
    let mut wallet = Box::new(DefaultWalletImpl::<'static, C>::new(context_id, node_client.clone()))
        as Box<dyn WalletInst<'static, L, C, K>>;
    let lc = match wallet.lc_provider() {
        Ok(wallet_lc) => {
            wallet_lc
        }
        Err(err) => {
            return  Err(err);
        }
    };
    match lc.set_top_level_directory(&config.data_file_dir) {
        Ok(_) => {
            ()
        }
        Err(err) => {
            return  Err(err);
        }
    };
    Ok(Arc::new(Mutex::new(wallet)))
}

pub fn get_chain_height(config: &str) -> Result<u64, Error> {
    let config = match Config::from_str(&config.to_string()) {
        Ok(config) => {
            config
        }, Err(_e) => {
            return Err(Error::GenericError(format!(
                "{}",
                "Unable to get wallet config"
            )))
        }
    };
    let wallet_config = match create_wallet_config(config.clone()) {
        Ok(wallet_conf) => {
            wallet_conf
        }
        Err(e) => {
            return  Err(e);
        }
    };
    // This entry point can fire before any wallet call, and the chain type
    // lives in the context.
    *LAST_CHAIN_TYPE.lock().unwrap() = Some(wallet_config.chain_type);
    let context_id = shared_context(wallet_config.chain_type)?;
    let node_api_secret = node_api_secret(&wallet_config)?;
    let node_client = HTTPNodeClient::new(context_id, vec![wallet_config.check_node_api_http_addr], node_api_secret)
        .map_err(|e| Error::ClientCallback(format!("{}", e)))?;
    let chain_tip = node_client.get_chain_tip()?;
    Ok(chain_tip.0)
}


/*

*/
pub fn wallet_scan_outputs(
    wallet: &Wallet,
    keychain_mask: Option<SecretKey>,
    start_height: Option<u64>,
    _number_of_blocks_to_scan: Option<u64>
) -> Result<String, Error> {
    let tip = {
        wallet_lock!(wallet, w);
        match w.w2n_client().get_chain_tip() {
            Ok(chain_tip) => {
                chain_tip.0
            },
            Err(_e) => {
                0
            }
        }
    };

    if tip == 0 {
        return Err(Error::GenericError(format!(
            "{}",
            "Unable to scan, could not determine chain height"
        )));
    }

    let start_height: u64 = match start_height {
        Some(h) => h,
        None => 1,
    };

    // MWC 7 scans against an anchor at the chain tip and records how far it
    // got itself, so a scan always runs from start_height to the tip. The
    // block count is not used, and the tip height is returned.
    let mut secp = new_secp()?;
    let scanned_to = owner::scan(
        wallet.clone(),
        &mut secp,
        keychain_mask.as_ref(),
        Some(start_height),
        None,
        false,
        false,
        None,
    )?;
    Ok(serde_json::to_string(&scanned_to).unwrap())
}


#[derive(Serialize, Deserialize)]
struct Strategy {
    selection_strategy_is_use_all: bool,
    total: u64,
    fee: u64,
}

/*
    Get transaction fees
    all possible Coin/Output selection strategies.
*/
pub fn tx_strategies(
    wallet: &Wallet,
    keychain_mask: Option<SecretKey>,
    amount: u64,
    minimum_confirmations: u64,
) -> Result<String, Error> {

    let mut result = vec![];
    let mut secp = new_secp()?;
    wallet_lock!(wallet, w);

    let args = InitTxArgs {
        src_acct_name: None,
        amount,
        minimum_confirmations,
        max_outputs: 500,
        num_change_outputs: 1,
        selection_strategy_is_use_all: false,
        estimate_only: Some(true),
        message: None,
        ..Default::default()
    };

    match owner::init_send_tx(&mut **w, &mut secp, keychain_mask.as_ref(), &mut None, &args, 1) {
        Ok(slate) => {
            result.push(Strategy {
                selection_strategy_is_use_all: false,
                total: slate.amount,
                fee: slate.fee,

            });
        }, Err(e) => {
            return Err(e);
        }
    }

    Ok(serde_json::to_string(&result).unwrap())
}

pub fn txs_get(
    wallet: &Wallet,
    keychain_mask: Option<SecretKey>,
    refresh_from_node: bool,
) -> Result<String, Error> {
    let api = owner_api(wallet)?;
    let txs = match api.retrieve_txs(
        keychain_mask.as_ref(),
        refresh_from_node,
        None,
        None,
        None,
        None,
    ) {
        Ok((_, _, tx_entries)) => {
            tx_entries
        }, Err(e) => {
            return  Err(e);
        }
    };

    Ok(tx_log_entries_json(&txs))
}

/// Serializes transaction log entries the way the 5.3 library did. MWC 7
/// dropped the unused `payment_proof` field; it is put back as null so the
/// JSON keeps its shape.
fn tx_log_entries_json(txs: &[mwc_wallet_libwallet::TxLogEntry]) -> String {
    let mut value = serde_json::to_value(txs).unwrap();
    if let Some(entries) = value.as_array_mut() {
        for entry in entries {
            if let Some(entry) = entry.as_object_mut() {
                entry.entry("payment_proof").or_insert(serde_json::Value::Null);
            }
        }
    }
    serde_json::to_string(&value).unwrap()
}

/*
    Init tx as sender
*/
pub fn tx_create(
    wallet: &Wallet,
    keychain_mask: Option<SecretKey>,
    amount: u64,
    minimum_confirmations: u64,
    selection_strategy_is_use_all: bool,
    _mwcmqs_config: &str,
    address: &str,
    note: &str,
) -> Result<String, Error> {
    let owner_api = owner_api(wallet)?;

    let message = match note {
        "" => None,
        _ => Some(note.to_string()),
    };

    let init_send_args = InitTxSendArgs {
        method: "mwcmqs".to_string(),
        dest: address.to_string(),
        apisecret: None,
        finalize: true,
        post_tx: true,
        fluff: true
    };

    let args = InitTxArgs {
        src_acct_name: Some("default".to_string()),
        amount,
        minimum_confirmations,
        max_outputs: 500,
        num_change_outputs: 1,
        selection_strategy_is_use_all,
        send_args: Some(init_send_args),
        message: message,
        ..Default::default()
    };

    // No TxSession: every step is stored as it happens, as in 5.3.
    match owner_api.init_send_tx(keychain_mask.as_ref(), None, &args, 1) {
        Ok(slate)=> {
            //Get transaction for the slate, we will use type to determing if we should finalize or receive tx
            let txs = match owner_api.retrieve_txs(
                keychain_mask.as_ref(),
                false,
                None,
                Some(slate.id),
                None,
                None,
            ) {
                Ok(txs_result) => {
                    txs_result
                }, Err(e) => {
                    return Err(e);
                }
            };

            // Get current chain height for proper TTL calculation.
            let current_height = {
                wallet_lock!(wallet, w);
                match w.w2n_client().get_chain_tip() {
                    Ok(chain_tip) => Some(chain_tip.0),
                    Err(_) => None,
                }
            };

            let final_result = (
                tx_log_entries_json(&txs.2),
                fix_slate_for_mwcqt_compatibility(wallet_context_id(wallet)?, &slate, current_height)?
            );
            let str_result = serde_json::to_string(&final_result).unwrap();
            Ok(str_result)
        },
        Err(e)=> {
            return Err(e);
        }
    }
}

/*
    Cancel tx by id
*/
pub fn tx_cancel(wallet: &Wallet, keychain_mask: Option<SecretKey>, tx_slate_id: Uuid) -> Result<String, Error> {
    let api = owner_api(wallet)?;
    match  api.cancel_tx(keychain_mask.as_ref(), None, Some(tx_slate_id)) {
        Ok(_) => {
            Ok("cancelled".to_owned())
        },Err(e) => {
            return Err(e);
        }
    }
}

/*
    Get transaction by slate id
*/
pub fn tx_get(wallet: &Wallet, refresh_from_node: bool, tx_slate_id: &str) -> Result<String, Error> {
    let api = owner_api(wallet)?;
    let uuid = Uuid::parse_str(tx_slate_id).map_err(|e| MWCWalletControllerError::GenericError(e.to_string())).unwrap();
    let txs = api.retrieve_txs(None, refresh_from_node, None, Some(uuid), None, None).unwrap();
    Ok(tx_log_entries_json(&txs.2))
}

pub fn convert_deci_to_nano(amount: f64) -> u64 {
    let base_nano = 1000000000;
    let nano = amount * base_nano as f64;
    nano as u64
}

pub fn nano_to_deci(amount: u64) -> f64 {
    let base_nano = 1000000000;
    let decimal = amount as f64 / base_nano as f64;
    decimal
}

/*

*/
pub fn open_wallet(config_json: &str, password: &str) -> Result<(Wallet, Option<SecretKey>), Error> {
    let config = match Config::from_str(&config_json.to_string()) {
        Ok(config) => {
            config
        }, Err(_e) => {
            return Err(Error::GenericError(format!(
                "{}",
                "Unable to get wallet config"
            )))
        }
    };
    let wallet = match get_wallet(&config) {
        Ok(wllet) => {
            wllet
        }
        Err(err) => {
            return  Err(err);
        }
    };
    let secp = new_secp()?;
    let mut secret_key = None;
    let mut opened = false;
    {
        let mut wallet_lock = wallet.lock();
        let lc = wallet_lock.lc_provider()?;
        if let Ok(exists_wallet) = lc.wallet_exists(None, None) {
            if exists_wallet {
                let temp = match lc.open_wallet(
                    &secp,
                    None,
                    ZeroingString::from(password),
                    false,
                    None) {
                    Ok(tmp_key) => {
                        tmp_key
                    }
                    Err(err) => {
                        return Err(err);
                    }
                };
                secret_key = temp;
                let wallet_inst = match lc.wallet_inst() {
                    Ok(wallet_backend) => {
                        wallet_backend
                    }
                    Err(err) => {
                        return Err(err);
                    }
                };
                if let Some(account) = config.account {
                    match wallet_inst.set_parent_key_id_by_name(&account) {
                        Ok(_) => {
                            ()
                        }
                        Err(err) => {
                            return  Err(err);
                        }
                    }
                    opened = true;
                }
            }
        }
    }
    if opened {
        Ok((wallet, secret_key))
    } else {
        Err(Error::WalletSeedDoesntExist)
    }
}


pub fn close_wallet(wallet: &Wallet) -> Result<String, Error> {
    let mut wallet_lock = wallet.lock();
    let lc = wallet_lock.lc_provider()?;
    match lc.wallet_exists(None, None)? {
        true => {
            lc.close_wallet(None)?
        }
        false => {
            return Err(
                Error::WalletSeedDoesntExist
            );
        }
    }
    Ok("Wallet has been closed".to_owned())
}

pub fn validate_address(str_address: &str) -> bool {
    let check = || -> Result<bool, Error> {
        let context_id = default_context()?;
        let secp = new_secp()?;
        Ok(match MWCMQSAddress::from_str(&secp, context_id, str_address) {
            Ok(addr) => addr.address_type() == AddressType::MWCMQS,
            Err(_) => false,
        })
    };
    check().unwrap_or(false)
}

pub fn delete_wallet(config: Config) -> Result<String, Error> {
    let mut result = String::from("");
    // get wallet object in order to use class methods
    let wallet = match get_wallet(&config) {
        Ok(wllet) => {
            wllet
        }
        Err(e) => {
            return  Err(e);
        }
    };
    //First close the wallet
    if let Ok(_) = close_wallet(&wallet) {
        let api = owner_api(&wallet)?;
        match api.delete_wallet(None) {
            Ok(_) => {
                result.push_str("deleted");
            }
            Err(err) => {
                return  Err(err);
            }
        };
    } else {
        return Err(
            Error::GenericError(format!("{}", "Error closing wallet"))
        );
    }
    Ok(result)
}

pub fn tx_send_http(
    wallet: &Wallet,
    keychain_mask: Option<SecretKey>,
    selection_strategy_is_use_all: bool,
    minimum_confirmations: u64,
    message: &str,
    amount: u64,
    address: &str,
) -> Result<String, Error>{
    let api = owner_api(wallet)?;
    let message = match message {
        "" => None,
        _ => Some(message.to_string()),
    };
    let init_send_args = InitTxSendArgs {
        method: "http".to_string(),
        dest: address.to_string(),
        finalize: true,
        post_tx: true,
        fluff: true,
        apisecret: None
    };

    let args = InitTxArgs {
        src_acct_name: Some("default".to_string()),
        amount,
        minimum_confirmations,
        max_outputs: 500,
        num_change_outputs: 1,
        selection_strategy_is_use_all,
        message: message,
        send_args: Some(init_send_args),
        ..Default::default()
    };

    match api.init_send_tx(keychain_mask.as_ref(), None, &args, 1) {
        Ok(slate) => {
            println!("{}", "CREATE_TX_SUCCESS");
            //Get transaction for slate, for UI display
            let txs = match api.retrieve_txs(
                keychain_mask.as_ref(),
                false,
                None,
                Some(slate.id),
                None,
                None,
            ) {
                Ok(txs_result) => {
                    txs_result
                }, Err(e) => {
                    return Err(e);
                }
            };

            // Get current chain height for proper TTL calculation.
            let current_height = {
                wallet_lock!(wallet, w);
                match w.w2n_client().get_chain_tip() {
                    Ok(chain_tip) => Some(chain_tip.0),
                    Err(_) => None,
                }
            };

            let tx_data = (
                tx_log_entries_json(&txs.2),
                fix_slate_for_mwcqt_compatibility(wallet_context_id(wallet)?, &slate, current_height)?
            );
            let str_tx_data = serde_json::to_string(&tx_data).unwrap();
            Ok(str_tx_data)
        } Err(err) => {
            println!("CREATE_TX_ERROR_IN_HTTP_SEND {}", err.to_string());
            return  Err(err);
        }
    }
}

/// A started MWCMQS listener.
///
/// The worker thread starts the broker and then waits for the broker thread
/// to end, so a finished worker means the broker has exited. Stop waits for
/// that before it reports success, which keeps a stopped broker from
/// resetting a newer broker's registration.
struct MwcMqsListener {
    id: u64,
    cancelled: Arc<AtomicBool>,
    // The wallet's context id, once the worker has read it; 0 before.
    context: Arc<AtomicU64>,
    worker_done: Arc<AtomicBool>,
    worker: StdMutex<Option<thread::JoinHandle<Result<(), String>>>>,
    watcher: StdMutex<Option<thread::JoinHandle<()>>>,
    watcher_thread: thread::Thread,
}

impl MwcMqsListener {
    fn finished(&self) -> bool {
        let thread_finished = |handle: Option<bool>| handle.unwrap_or(true);
        self.worker_done.load(AtomicOrdering::SeqCst)
            && thread_finished(self.worker.lock().unwrap().as_ref().map(|w| w.is_finished()))
            && thread_finished(self.watcher.lock().unwrap().as_ref().map(|w| w.is_finished()))
    }
}

// The one listener of this process. Dart refers to it by id, so a Dart
// isolate that did not start it (after a hot restart, or a new Flutter
// engine in the same process) can still find, stop and replace it, and a
// stale id can never reach freed memory.
static MWCMQS_LISTENER: StdMutex<Option<Arc<MwcMqsListener>>> = StdMutex::new(None);
static MWCMQS_LISTENER_NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn mwcmqs_listener(id: u64) -> Option<Arc<MwcMqsListener>> {
    MWCMQS_LISTENER
        .lock()
        .unwrap()
        .as_ref()
        .filter(|listener| listener.id == id)
        .cloned()
}

// Sets the flag and wakes the watcher when the worker ends, including by
// panic.
struct WorkerDone(Arc<AtomicBool>, thread::Thread);

impl Drop for WorkerDone {
    fn drop(&mut self) {
        self.0.store(true, AtomicOrdering::SeqCst);
        self.1.unpark();
    }
}

// How long one stop call waits for the broker thread to exit. The relay
// request that wakes the broker comes first and has its own 60 s timeout.
const MWCMQS_LISTENER_STOP_WAIT: Duration = Duration::from_secs(10);
const MWCMQS_LISTENER_POLL: Duration = Duration::from_millis(50);
// How often a cancelled listener's broker is woken again. `stop` sends the
// wake request before it clears `running`, so the broker can already be in a
// new long poll by then.
const MWCMQS_LISTENER_WAKE_INTERVAL: Duration = Duration::from_secs(2);

const MWCMQS_LISTENER_STARTING: i32 = 0;
const MWCMQS_LISTENER_RUNNING: i32 = 1;
const MWCMQS_LISTENER_STOPPING: i32 = 2;
const MWCMQS_LISTENER_EXITED: i32 = 3;

fn run_mwcmqs_listener(
    wallet_data: &str,
    mwcmqs_config: &str,
    cancelled: &AtomicBool,
    context: &AtomicU64,
) -> Result<(), String> {
    install_panic_hook();
    let (wlt, sek_key): (u64, Option<SecretKey>) =
        serde_json::from_str(wallet_data).map_err(|e| e.to_string())?;
    let mwcmqs_conf =
        serde_json::from_str::<MQSConfig>(mwcmqs_config).map_err(|e| e.to_string())?;
    let relay = format!("{}:{}", mwcmqs_conf.mwcmqs_domain, mwcmqs_conf.mwcmqs_port);
    if cancelled.load(AtomicOrdering::SeqCst) {
        return Err("MWCMQS listener start was cancelled".to_string());
    }

    unsafe {
        ensure_wallet!(wlt, wallet);
        let context_id = wallet_context_id(wallet).map_err(|e| e.to_string())?;
        context.store(context_id as u64, AtomicOrdering::SeqCst);
        // Only this process's one listener registers a broker, and the
        // previous one has finished, so anything registered under this
        // context is left over. Upstream refuses to start while one is.
        let _ = mwc_wallet_impls::adapters::reset_mwcmqs_brocker(context_id);
        if cancelled.load(AtomicOrdering::SeqCst) {
            return Err("MWCMQS listener start was cancelled".to_string());
        }
        // Waits until the broker thread ends.
        controller::init_start_mwcmqs_listener(
            wallet.clone(),
            mwcmqs_conf,
            Arc::new(Mutex::new(sek_key)),
            true,
        )
        .map_err(|e| format!("Error starting MWCMQS listener: {}", e))?;
        let _ = mwc_wallet_impls::adapters::reset_mwcmqs_brocker(context_id);
    }

    if cancelled.load(AtomicOrdering::SeqCst) {
        Ok(())
    } else {
        Err(format!(
            "MWCMQS listener for {} stopped on its own; the relay may be unreachable",
            relay
        ))
    }
}

// Once the listener is cancelled, stops and wakes its broker until the
// worker ends; until then it sleeps. The broker is kept after its
// registration is cleared: its thread can still mark it running if it had
// not reached its loop when it was stopped. While this worker runs no other
// listener can be started, so clearing the registry again is safe.
fn watch_mwcmqs_listener(cancelled: &AtomicBool, worker_done: &AtomicBool, context: &AtomicU64) {
    let mut last_stop: Option<Instant> = None;
    while !worker_done.load(AtomicOrdering::SeqCst) {
        if !cancelled.load(AtomicOrdering::SeqCst) {
            thread::park();
            continue;
        }
        let context_id = context.load(AtomicOrdering::SeqCst) as u32;
        let wake_due = last_stop
            .map_or(true, |stopped| stopped.elapsed() >= MWCMQS_LISTENER_WAKE_INTERVAL);
        // The worker may still be starting the broker when it is cancelled,
        // so stop it again until the worker ends.
        if context_id != 0 && wake_due {
            let _ = mwc_wallet_impls::adapters::reset_mwcmqs_brocker(context_id);
            last_stop = Some(Instant::now());
        }
        thread::park_timeout(MWCMQS_LISTENER_POLL);
    }
}

/// Start the MWCMQS listener and return its id, or 0 if a listener is
/// already registered or its threads could not be created. The id is
/// released by `mwc_listener_cancel` once that reports the listener stopped.
#[no_mangle]
pub unsafe extern "C" fn mwc_rust_mwcmqs_listener_start(
    wallet: *const c_char,
    mwcmqs_config: *const c_char,
) -> *mut c_void {
    install_panic_hook();
    let wallet_data = CStr::from_ptr(wallet).to_str().unwrap().to_string();
    let mwcmqs_config = CStr::from_ptr(mwcmqs_config).to_str().unwrap().to_string();

    let mut slot = MWCMQS_LISTENER.lock().unwrap();
    if slot.is_some() {
        return std::ptr::null_mut();
    }

    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_done = Arc::new(AtomicBool::new(false));
    let context = Arc::new(AtomicU64::new(0));

    let watcher_cancelled = cancelled.clone();
    let watcher_done = worker_done.clone();
    let watcher_context = context.clone();
    let watcher = match thread::Builder::new()
        .name("mwcmqs-listener-stop".to_string())
        .spawn(move || watch_mwcmqs_listener(&watcher_cancelled, &watcher_done, &watcher_context))
    {
        Ok(watcher) => watcher,
        Err(_) => return std::ptr::null_mut(),
    };
    let watcher_thread = watcher.thread().clone();

    let worker_cancelled = cancelled.clone();
    let worker_context = context.clone();
    let done = WorkerDone(worker_done.clone(), watcher_thread.clone());
    let worker = thread::Builder::new()
        .name("mwcmqs-listener".to_string())
        .spawn(move || {
            let _done = done;
            run_mwcmqs_listener(&wallet_data, &mwcmqs_config, &worker_cancelled, &worker_context)
        });
    let worker = match worker {
        Ok(worker) => worker,
        Err(_) => {
            worker_done.store(true, AtomicOrdering::SeqCst);
            watcher_thread.unpark();
            let _ = watcher.join();
            return std::ptr::null_mut();
        }
    };

    let id = MWCMQS_LISTENER_NEXT_ID.fetch_add(1, AtomicOrdering::SeqCst);
    *slot = Some(Arc::new(MwcMqsListener {
        id,
        cancelled,
        context,
        worker_done,
        worker: StdMutex::new(Some(worker)),
        watcher: StdMutex::new(Some(watcher)),
        watcher_thread,
    }));
    id as usize as *mut c_void
}

/// The id of the registered listener, or 0 if there is none.
#[no_mangle]
pub extern "C" fn mwc_rust_mwcmqs_listener_current() -> *mut c_void {
    MWCMQS_LISTENER
        .lock()
        .unwrap()
        .as_ref()
        .map_or(0, |listener| listener.id) as usize as *mut c_void
}

/// The state of a listener: 0 starting, 1 running, 2 stopping, 3 exited. An
/// id that is no longer registered reads as exited. An exited listener's
/// error is returned by `mwc_listener_cancel`.
#[no_mangle]
pub extern "C" fn mwc_rust_mwcmqs_listener_status(handler: *mut c_void) -> i32 {
    let listener = match mwcmqs_listener(handler as usize as u64) {
        Some(listener) => listener,
        None => return MWCMQS_LISTENER_EXITED,
    };
    let context_id = listener.context.load(AtomicOrdering::SeqCst) as u32;
    if listener.worker_done.load(AtomicOrdering::SeqCst) {
        MWCMQS_LISTENER_EXITED
    } else if listener.cancelled.load(AtomicOrdering::SeqCst) {
        MWCMQS_LISTENER_STOPPING
    } else if context_id != 0
        && mwc_wallet_impls::adapters::get_mwcmqs_brocker(context_id)
            .map_or(false, |(_, subscriber)| subscriber.is_mqs_running())
    {
        MWCMQS_LISTENER_RUNNING
    } else {
        MWCMQS_LISTENER_STARTING
    }
}

/// Stop a listener and wait for its broker thread to exit.
///
/// Returns a JSON object, to be released with `mwc_string_free`:
/// `{"stopped": bool, "error": string or null}`. When `stopped` is true the
/// listener is gone, and `error` is why it ended, if it ended on its own. An
/// id that is no longer registered reports stopped. When `stopped` is false
/// the listener is still stopping, stays registered, and the call can be
/// repeated.
#[no_mangle]
pub extern "C" fn mwc_listener_cancel(handler: *mut c_void) -> *mut c_char {
    let response = |stopped: bool, error: Option<String>| {
        let json = serde_json::json!({ "stopped": stopped, "error": error }).to_string();
        CString::new(json).unwrap().into_raw()
    };
    let id = handler as usize as u64;
    let listener = match mwcmqs_listener(id) {
        Some(listener) => listener,
        None => return response(true, None),
    };

    listener.cancelled.store(true, AtomicOrdering::SeqCst);
    listener.watcher_thread.unpark();
    let deadline = Instant::now() + MWCMQS_LISTENER_STOP_WAIT;
    while !listener.finished() {
        if Instant::now() >= deadline {
            return response(false, None);
        }
        thread::sleep(MWCMQS_LISTENER_POLL);
    }

    {
        let mut slot = MWCMQS_LISTENER.lock().unwrap();
        if slot.as_ref().map_or(false, |registered| registered.id == id) {
            *slot = None;
        }
    }
    if let Some(watcher) = listener.watcher.lock().unwrap().take() {
        let _ = watcher.join();
    }
    let worker = listener.worker.lock().unwrap().take();
    let error = match worker.map(|worker| worker.join()) {
        Some(Ok(Ok(()))) => None,
        Some(Ok(Err(error))) => Some(error),
        Some(Err(_)) => Some("MWCMQS listener panicked".to_string()),
        // Another stop call already reported this listener's result.
        None => None,
    };
    response(true, error)
}

#[cfg(all(test, unix))]
mod legacy_permission_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(path: &std::path::Path) -> u32 {
        std::fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn group_write_is_cleared_from_a_53_wallet_tree() {
        let root = std::env::temp_dir().join(format!("libmwc-perms-{}", Uuid::new_v4()));
        let data = root.join("wallet_data");
        let db = data.join("db");
        std::fs::create_dir_all(&db).unwrap();
        let seed = data.join("wallet.seed");
        std::fs::write(&seed, b"{}").unwrap();
        let shared = data.join("shared");
        std::fs::create_dir(&shared).unwrap();
        for (path, m) in [(&root, 0o775), (&data, 0o775), (&db, 0o775), (&seed, 0o664), (&shared, 0o777)] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(m)).unwrap();
        }

        tighten_legacy_wallet_permissions(root.to_str().unwrap());

        assert_eq!(mode(&data), 0o755);
        assert_eq!(mode(&db), 0o755);
        assert_eq!(mode(&seed), 0o644);
        // World-writable entries are left for MWC 7 to reject, and nothing
        // above wallet_data is touched.
        assert_eq!(mode(&shared), 0o777);
        assert_eq!(mode(&root), 0o775);
        std::fs::remove_dir_all(&root).unwrap();
    }
}

#[cfg(test)]
mod mwcmqs_listener_tests {
    use super::*;

    #[test]
    fn a_listener_that_cannot_start_reports_why() {
        let wallet = CString::new("not a wallet handle").unwrap();
        let config = CString::new(r#"{"mwcmqs_domain":"localhost","mwcmqs_port":1}"#).unwrap();
        unsafe {
            let listener = mwc_rust_mwcmqs_listener_start(wallet.as_ptr(), config.as_ptr());
            assert!(!listener.is_null());
            assert_eq!(mwc_rust_mwcmqs_listener_current(), listener);
            // One listener per process.
            assert!(mwc_rust_mwcmqs_listener_start(wallet.as_ptr(), config.as_ptr()).is_null());
            let deadline = Instant::now() + Duration::from_secs(10);
            while mwc_rust_mwcmqs_listener_status(listener) != MWCMQS_LISTENER_EXITED {
                assert!(Instant::now() < deadline, "the worker did not exit");
                thread::sleep(MWCMQS_LISTENER_POLL);
            }

            let result = mwc_listener_cancel(listener);
            let json: serde_json::Value =
                serde_json::from_str(CStr::from_ptr(result).to_str().unwrap()).unwrap();
            crate::strings::mwc_string_free(result);
            assert_eq!(json["stopped"], true);
            assert!(json["error"].as_str().unwrap().contains("expected"));
            assert!(mwc_rust_mwcmqs_listener_current().is_null());
            assert_eq!(mwc_rust_mwcmqs_listener_status(listener), MWCMQS_LISTENER_EXITED);

            // A released id reports stopped instead of reaching freed memory.
            let again = mwc_listener_cancel(listener);
            let json: serde_json::Value =
                serde_json::from_str(CStr::from_ptr(again).to_str().unwrap()).unwrap();
            crate::strings::mwc_string_free(again);
            assert_eq!(json["stopped"], true);
        }
    }
}

// ==================================================
// SLATEPACK FUNCTIONS
// ==================================================

#[no_mangle]
pub unsafe extern "C" fn mwc_rust_encode_slatepack(
    slate_json: *const c_char,
    recipient_address: *const c_char,
) -> *const c_char {
    let result = match _encode_slatepack(
        slate_json,
        recipient_address,
    ) {
        Ok(slatepack_str) => {
            slatepack_str
        }, Err(e) => {
            let error_msg = format!("Error: {}", &e.to_string());
            let error_msg_ptr = CString::new(error_msg).unwrap();
            let ptr = error_msg_ptr.as_ptr();
            std::mem::forget(error_msg_ptr);
            ptr
        }
    };
    result
}

#[no_mangle]
pub unsafe extern "C" fn mwc_rust_encode_slatepack_enhanced(
    wallet: *const c_char,
    slate_json: *const c_char,
    recipient_address: *const c_char,
) -> *const c_char {
    let result = match _encode_slatepack_enhanced(
        wallet,
        slate_json,
        recipient_address,
    ) {
        Ok(slatepack_str) => {
            slatepack_str
        }, Err(e) => {
            let error_msg = format!("Error: {}", &e.to_string());
            let error_msg_ptr = CString::new(error_msg).unwrap();
            let ptr = error_msg_ptr.as_ptr();
            std::mem::forget(error_msg_ptr);
            ptr
        }
    };
    result
}

#[no_mangle]
pub unsafe extern "C" fn mwc_rust_decode_slatepack(
    slatepack_str: *const c_char,
) -> *const c_char {
    let result = match _decode_slatepack(slatepack_str) {
        Ok(result_json) => {
            result_json
        }, Err(e) => {
            // Return proper JSON error response matching SlatepackDecodeResult structure.
            let error_response = serde_json::json!({
                "slate_json": "",
                "sender": null,
                "recipient": null,
                "success": false,
                "error": e.to_string()
            });
            let error_json = serde_json::to_string(&error_response).unwrap_or_else(|_| 
                format!(r#"{{"slate_json":"","success":false,"error":"{}"}}"#, e.to_string())
            );
            let error_msg_ptr = CString::new(error_json).unwrap();
            let ptr = error_msg_ptr.as_ptr();
            std::mem::forget(error_msg_ptr);
            ptr
        }
    };
    result
}

// Wallet-aware slatepack decode that can decrypt when wallet keys are available.
#[no_mangle]
pub unsafe extern "C" fn mwc_rust_decode_slatepack_enhanced(
    wallet: *const c_char,
    slatepack_str: *const c_char,
) -> *const c_char {
    let c_wallet = CStr::from_ptr(wallet);
    let c_slatepack = CStr::from_ptr(slatepack_str);

    let wallet_str = c_wallet.to_str().unwrap();
    let slatepack = c_slatepack.to_str().unwrap();

    let parsed: Result<(u64, Option<SecretKey>), _> = serde_json::from_str(wallet_str);
    if parsed.is_err() {
        let error_response = serde_json::json!({
            "slate_json": "",
            "sender": null,
            "recipient": null,
            "success": false,
            "error": format!("Failed to parse wallet handle: {}", parsed.err().unwrap())
        });
        let error_json = CString::new(serde_json::to_string(&error_response).unwrap()).unwrap();
        let ptr = error_json.as_ptr();
        std::mem::forget(error_json);
        return ptr;
    }

    let (wlt, _sek) = parsed.unwrap();
    ensure_wallet!(wlt, wallet);

    let result = match slatepack::decode_slatepack_with_wallet(slatepack, Some(&wallet)) {
        Ok((slate_json, sender_info, recipient_info)) => {
            let decode_response = serde_json::json!({
                "slate_json": slate_json,
                "sender": sender_info,
                "recipient": recipient_info
            });
            let result_json = serde_json::to_string(&decode_response)
                .map_err(|e| Error::GenericError(format!("Failed to serialize decode result: {}", e)));
            match result_json {
                Ok(s) => {
                    let out = CString::new(s).unwrap();
                    let p = out.as_ptr();
                    std::mem::forget(out);
                    p
                }
                Err(e) => {
                    let error_response = serde_json::json!({
                        "slate_json": "",
                        "sender": null,
                        "recipient": null,
                        "success": false,
                        "error": e.to_string()
                    });
                    let err = CString::new(serde_json::to_string(&error_response).unwrap()).unwrap();
                    let p = err.as_ptr();
                    std::mem::forget(err);
                    p
                }
            }
        }
        Err(e) => {
            let error_response = serde_json::json!({
                "slate_json": "",
                "sender": null,
                "recipient": null,
                "success": false,
                "error": e.to_string()
            });
            let err = CString::new(serde_json::to_string(&error_response).unwrap()).unwrap();
            let p = err.as_ptr();
            std::mem::forget(err);
            p
        }
    };

    result
}

unsafe fn _encode_slatepack(
    slate_json: *const c_char,
    recipient_address: *const c_char,
) -> Result<*const c_char, Error> {
    let c_slate_json = CStr::from_ptr(slate_json);
    let c_recipient_address = CStr::from_ptr(recipient_address);

    let str_slate_json = c_slate_json.to_str().unwrap();
    let str_recipient_address = c_recipient_address.to_str().unwrap();

    // Convert empty string to None for recipient address.
    let recipient_opt = if str_recipient_address.is_empty() {
        None
    } else {
        Some(str_recipient_address)
    };

    let slatepack_str = slatepack::encode_slatepack(str_slate_json, recipient_opt)?;

    let result = CString::new(slatepack_str).unwrap();
    let ptr = result.as_ptr();
    std::mem::forget(result);
    Ok(ptr)
}

// ==================================================
// TX RECEIVE / FINALIZE (Slatepack Step 2 and 3)
// ==================================================

fn _tx_receive_core(
    wallet: &Wallet,
    keychain_mask: Option<SecretKey>,
    slate_json: &str,
) -> Result<String, Error> {
    let context_id = wallet_context_id(wallet)?;
    // Inflate & upgrade slate
    let slate = Slate::deserialize_upgrade_plain(context_id, slate_json)?;

    // Use libwallet foreign receive directly (matches mwc713).
    // Scope the wallet lock guard so it is released before Owner API calls
    // to avoid deadlocks.
    let updated_slate = {
        let mut secp = new_secp()?;
        wallet_lock!(wallet, w);
        let dest_acct_name: Option<String> = None; // or Some("default".to_string())
        let mut tx_session = TxSession::new();
        let received = mwc_wallet_libwallet::foreign::receive_tx(
            &mut **w,
            &mut secp,
            keychain_mask.as_ref(),
            &mut tx_session,
            &slate,
            None,                 // address
            None,                 // authenticated sender
            None,                 // output_amounts
            &dest_acct_name,      // dest account name
            None,                 // message
            true,                 // refresh_from_node
        )?;
        // MWC 7 keeps a receive in memory until the caller saves it. The
        // response slate goes back to Dart, which sends it later, so store the
        // context, outputs and log entry now, as 5.3 did.
        if !tx_session.is_empty() {
            tx_session.save_tx_data(&secp, &mut **w, keychain_mask.as_ref(), &received.0.id)?;
        }
        received.0
    };

    // Build the same composite tuple shape as init_send does: (txs_json, slate_json)
    let owner_api = owner_api(wallet)?;
    let txs = owner_api.retrieve_txs(
        keychain_mask.as_ref(),
        false,                 // refresh_from_node
        None,                  // tx_id
        Some(updated_slate.id),// tx_slate_id
        None,                  // query args
        None,                  // show_last_four_days
    )?;

    // Get current chain height for proper TTL calculation.
    let current_height = {
        wallet_lock!(wallet, w);
        match w.w2n_client().get_chain_tip() {
            Ok(chain_tip) => Some(chain_tip.0),
            Err(_) => None,
        }
    };

    let pair = (
        tx_log_entries_json(&txs.2),
        fix_slate_for_mwcqt_compatibility(wallet_context_id(wallet)?, &updated_slate, current_height)?,
    );
    Ok(serde_json::to_string(&pair).unwrap())
}

fn _tx_finalize_core(
    wallet: &Wallet,
    keychain_mask: Option<SecretKey>,
    slate_json: &str,
) -> Result<(String, bool), Error> {
    let context_id = wallet_context_id(wallet)?;
    // Inflate & upgrade slate
    let slate = Slate::deserialize_upgrade_plain(context_id, slate_json)?;

    // Finalize the transaction. Without a TxSession the stored context is
    // used and the finalized transaction is stored right away.
    let owner_api = owner_api(wallet)?;
    let finalized = owner_api.finalize_tx(keychain_mask.as_ref(), None, &slate, true)?;

    // Post the finalized transaction to the network via node client.
    let posted = {
        wallet_lock!(wallet, w);
        if let Some(ref tx) = finalized.tx {
            match owner::post_tx(w.get_context_id(), w.w2n_client(), tx, true) {
                Ok(_) => {
                    debug!("Transaction posted (broadcast) for mining");
                    true
                },
                Err(e) => {
                    debug!("Warning: Failed to post (broadcast) transaction to network: {}", e);
                    false
                }
            }
        } else {
            debug!("Warning: Finalized slate does not contain a transaction to post");
            false
        }
    };

    // Build the same composite tuple shape as init_send does: (txs_json, slate_json).
    let txs = owner_api.retrieve_txs(
        keychain_mask.as_ref(),
        false,                 // refresh_from_node
        None,                  // tx_id
        Some(finalized.id),    // tx_slate_id
        None,                  // query args
        None,                  // show_last_four_days
    )?;

    // Get current chain height for proper TTL calculation.
    let current_height = {
        wallet_lock!(wallet, w);
        match w.w2n_client().get_chain_tip() {
            Ok(chain_tip) => Some(chain_tip.0),
            Err(_) => None,
        }
    };

    let pair = (
        tx_log_entries_json(&txs.2),
        fix_slate_for_mwcqt_compatibility(wallet_context_id(wallet)?, &finalized, current_height)?,
    );
    Ok((serde_json::to_string(&pair).unwrap(), posted))
}

#[no_mangle]
pub unsafe extern "C" fn mwc_rust_tx_receive(
    wallet: *const c_char,
    slate_json: *const c_char,
) -> *const c_char {
    let wallet_str = CStr::from_ptr(wallet).to_str().unwrap();
    let slate_str = CStr::from_ptr(slate_json).to_str().unwrap();

    let (wlt, sek_key): (u64, Option<SecretKey>) = serde_json::from_str(wallet_str).unwrap();
    ensure_wallet!(wlt, wallet);

    let out = match _tx_receive_core(&wallet, sek_key.clone(), slate_str) {
        Ok(processed_slate) => {
            // Keep shape: (<slate_json>, {"slate_msg":""})
            let empty_json = r#"{\"slate_msg\": \"\"}"#;
            let response_tuple = (&processed_slate, &empty_json);
            serde_json::to_string(&response_tuple).unwrap()
        }
        Err(e) => format!("Error {}", e),
    };

    let c_out = CString::new(out).unwrap();
    let p = c_out.as_ptr();
    std::mem::forget(c_out);
    p
}

#[no_mangle]
pub unsafe extern "C" fn mwc_rust_tx_finalize(
    wallet: *const c_char,
    slate_json: *const c_char,
) -> *const c_char {
    let wallet_str = CStr::from_ptr(wallet).to_str().unwrap();
    let slate_str = CStr::from_ptr(slate_json).to_str().unwrap();

    let (wlt, sek_key): (u64, Option<SecretKey>) = serde_json::from_str(wallet_str).unwrap();
    ensure_wallet!(wlt, wallet);

    let out = match _tx_finalize_core(&wallet, sek_key.clone(), slate_str) {
        Ok((final_slate, posted)) => {
            let metadata = serde_json::json!({
                "slate_msg": "",
                "posted": posted,
            })
            .to_string();
            let response_tuple = (&final_slate, &metadata);
            serde_json::to_string(&response_tuple).unwrap()
        }
        Err(e) => format!("Error {}", e),
    };

    let c_out = CString::new(out).unwrap();
    let p = c_out.as_ptr();
    std::mem::forget(c_out);
    p
}

// Initialize a send transaction without finalizing/posting (produce S1 slate JSON).
#[no_mangle]
pub unsafe extern "C" fn mwc_rust_tx_init(
    wallet: *const c_char,
    selection_strategy_is_use_all: *const c_char,
    minimum_confirmations: *const c_char,
    message: *const c_char,
    amount: *const c_char,
) -> *const c_char {
    let wallet_str = CStr::from_ptr(wallet).to_str().unwrap();
    let (wlt, sek_key): (u64, Option<SecretKey>) = match serde_json::from_str(wallet_str) {
        Ok(data) => data,
        Err(e) => {
            let err = CString::new(format!("Error: Failed to parse wallet handle: {}", e)).unwrap();
            let p = err.as_ptr();
            std::mem::forget(err);
            return p;
        }
    };
    ensure_wallet!(wlt, wallet);

    let c_use_all = CStr::from_ptr(selection_strategy_is_use_all);
    let use_all_flag: u64 = c_use_all.to_str().unwrap().parse().unwrap_or(0);
    let use_all = use_all_flag != 0;

    let c_min_conf = CStr::from_ptr(minimum_confirmations);
    let min_conf: u64 = c_min_conf.to_str().unwrap().parse().unwrap_or(1);

    let c_msg = CStr::from_ptr(message);
    let msg_str = c_msg.to_str().unwrap_or("");

    let c_amount = CStr::from_ptr(amount);
    let amount_val: u64 = match c_amount.to_str().unwrap_or("0").parse() { Ok(v) => v, Err(_) => 0 };

    let out = match _tx_init_core(&wallet, sek_key.clone(), use_all, min_conf, msg_str, amount_val) {
        Ok(s) => s,
        Err(e) => format!("Error: {}", e),
    };
    let c_out = CString::new(out).unwrap();
    let p = c_out.as_ptr();
    std::mem::forget(c_out);
    p
}

fn _tx_init_core(
    wallet: &Wallet,
    keychain_mask: Option<SecretKey>,
    selection_strategy_is_use_all: bool,
    minimum_confirmations: u64,
    message: &str,
    amount: u64,
) -> Result<String, Error> {
    let api = owner_api(wallet)?;
    let message_opt = if message.is_empty() { None } else { Some(message.to_string()) };

    let args = InitTxArgs {
        src_acct_name: Some("default".to_string()),
        amount,
        minimum_confirmations,
        max_outputs: 500,
        num_change_outputs: 1,
        selection_strategy_is_use_all,
        message: message_opt,
        send_args: None, // Produce offline S1.
        ..Default::default()
    };

    // Without a TxSession, init_send_tx stores the context and the log entry
    // right away, and tx_lock_outputs stores the locks: the slatepack goes out
    // now and comes back in a later call.
    let slate = api.init_send_tx(keychain_mask.as_ref(), None, &args, 1)?;

    // Lock selected outputs to preserve context for finalize (mirrors mwc713 file/offline flow).
    // Address tag is informational.
    api.tx_lock_outputs(
        keychain_mask.as_ref(),
        None,
        &slate,
        Some("offline".to_string()),
        0,
    )?;

    // Get current chain height for proper TTL calculation.
    let current_height = {
        wallet_lock!(wallet, w);
        match w.w2n_client().get_chain_tip() {
            Ok(chain_tip) => Some(chain_tip.0),
            Err(_) => None,
        }
    };

    fix_slate_for_mwcqt_compatibility(wallet_context_id(wallet)?, &slate, current_height)
}

unsafe fn _encode_slatepack_enhanced(
    wallet: *const c_char,
    slate_json: *const c_char,
    recipient_address: *const c_char,
) -> Result<*const c_char, Error> {
    let c_wallet = CStr::from_ptr(wallet);
    let c_slate_json = CStr::from_ptr(slate_json);
    let c_recipient_address = CStr::from_ptr(recipient_address);

    let str_wallet = c_wallet.to_str().unwrap();
    let str_slate_json = c_slate_json.to_str().unwrap();
    let str_recipient_address = c_recipient_address.to_str().unwrap();

    // Parse wallet handle.
    let wallet_handle: (u64, Option<u64>) = serde_json::from_str(str_wallet)
        .map_err(|e| Error::GenericError(format!("Failed to parse wallet handle: {}", e)))?;
    
    // Get wallet instance.
    let wallet_ptr = wallet_handle.0 as *mut Wallet;
    let wallet_instance = &*(wallet_ptr);

    // Convert empty string to None for recipient address.
    let recipient_opt = if str_recipient_address.is_empty() {
        None
    } else {
        Some(str_recipient_address)
    };

    let slatepack_str = slatepack::encode_slatepack_with_wallet(
        str_slate_json, 
        recipient_opt,
        Some(wallet_instance)
    )?;

    let result = CString::new(slatepack_str).unwrap();
    let ptr = result.as_ptr();
    std::mem::forget(result);
    Ok(ptr)
}

unsafe fn _decode_slatepack(
    slatepack_str: *const c_char,
) -> Result<*const c_char, Error> {
    let c_slatepack_str = CStr::from_ptr(slatepack_str);
    let str_slatepack_str = c_slatepack_str.to_str().unwrap();

    let (slate_json, sender_info, recipient_info) = slatepack::decode_slatepack(str_slatepack_str)?;
    
    let decode_response = serde_json::json!({
        "slate_json": slate_json,
        "sender": sender_info,
        "recipient": recipient_info
    });

    let result_json = serde_json::to_string(&decode_response)
        .map_err(|e| Error::GenericError(format!("Failed to serialize decode result: {}", e)))?;

    let result = CString::new(result_json).unwrap();
    let ptr = result.as_ptr();
    std::mem::forget(result);
    Ok(ptr)
}
