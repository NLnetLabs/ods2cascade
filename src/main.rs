mod io;
mod schema;

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Display,
    hash::{Hash, Hasher},
    io::Write,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    str::FromStr,
};

use anyhow::{anyhow, bail};
use cascade_hsm_bridge_cfg::daemonbase::process::{GroupId, UserId};
use cascade_policy::{
    VersionedSpec,
    v1::{
        CskManagementSpec, DsAlgorithmSpec, KeyGenerationParametersSpec, KeyManagerGenerationSpec,
        KeyManagerRecordsSpec, KeyManagerSpec, KeyValiditySpec, KskManagementSpec, LoaderSpec,
        NameserverCommsSpec, OutboundSpec, RecordSigningSpec, RolloverSpec, ServerSpec,
        SignerDenialSpec, SignerSerialPolicySpec, SignerSpec, SimpleNameserverCommsSpec, TimeSpan,
        ZskManagementSpec,
    },
};
use quick_xml::DeError;
use schema::xml::addns::{Adapter, Outbound};
use schema::xml::conf::Configuration;
use schema::xml::kasp::{Csk, KASP, Ksk, Zsk};
use schema::xml::zone_list::ZoneList;
use serde::Deserialize;
#[cfg(not(test))]
use sqlx::{Connection, MySqlConnection, SqliteConnection};

#[cfg(not(test))]
use crate::schema::xml::conf::{Host, Mysql};
use crate::schema::xml::{
    common::{DenialEnum, SerialEnum},
    conf::DatastoreEnum,
    kasp::{KskRollType, ZskRollType},
    signconf::SignerConfiguration,
};
use crate::{
    io::{Fs, FsOps},
    schema::xml::conf::Privileges,
};

#[tokio::main]
async fn main() {
    // Poor mans CLI argument parsing. We don't need Clap (yet).
    let mut args = std::env::args().collect::<Vec<_>>();
    let prog_name = args.remove(0);

    if let Some(true) = args.first().map(|arg| arg == "--version" || arg == "-V") {
        println!("{}", env!("ODS2CASCADE_BUILD_VERSION"));
        std::process::exit(0);
    }

    let mut force = ForceMode::Disabled;
    if let Some(idx) = args.iter().position(|arg| arg == "--force" || arg == "-f") {
        force = ForceMode::Enabled;
        args.remove(idx);
    }

    if args.len() != 3 || args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!(
            "Usage: {prog_name} [OPTIONS] <path/to/cascade.toml> <path/to/opendnssec/conf.xml> <path/to/write/files/to>"
        );
        println!();
        println!("Options:");
        println!(
            "  -f, --force    Ignore configuration issues or Cascade lack of support for settings where possible"
        );
        println!("  -h, --help     Print help");
        println!("  -V, --version  Print version");
        println!();
        println!(
            "NOTE: This tool will NOT modify your existing OpenDNSSEC or Cascade installation."
        );
        std::process::exit(1);
    }

    #[allow(clippy::get_first)]
    let c_conf_toml_path = args.get(0).unwrap();
    let o_conf_xml_path = args.get(1).unwrap();
    let output_dir_path = args.get(2).unwrap();

    println!("ods2cascade version {}", env!("ODS2CASCADE_BUILD_VERSION"));

    if let Err(err) = Migrator::migrate(
        c_conf_toml_path,
        o_conf_xml_path,
        output_dir_path,
        force,
        &Fs::new(),
    )
    .await
    {
        eprintln!("ERROR: {err}");
        std::process::exit(1);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum MigrateError {
    KaspPolicySetIsEmpty,
    OnlyUnusedKaspPoliciesFound,
    NotYetSupportedByCascade(Vec<String>),
    InconsistentState(String),
    OutdatedState(String),
}

impl std::fmt::Display for MigrateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MigrateError::KaspPolicySetIsEmpty => {
                f.write_str("No OpenDNSSEC KASP policies defined, nothing to migrate.")
            }
            MigrateError::OnlyUnusedKaspPoliciesFound => {
                f.write_str("None of the found OpenDNSSEC KASP policies appear to be in use, nothing to migrate.")
            }
            MigrateError::NotYetSupportedByCascade(features) => {
                write!(f, "This version of ods2cascade is not aware of support for the following features in Cascade. Upgrade to a newer version of ods2cascade if available. Unsupported features:\n  - {}", features.join("\n  - "))
            }
            MigrateError::InconsistentState(err) => write!(f, "Inconsistent state: {err}"),
            MigrateError::OutdatedState(err) => write!(f, "Outdated state: {err}"),
        }
    }
}

impl std::error::Error for MigrateError {}

struct Migrator;

#[derive(Clone, Copy, Debug, Default)]
enum ForceMode {
    /// Potential problems will cause the migration to be aborted.
    #[default]
    Disabled,

    /// Tolerate potential problems and warn about this mode of operation.
    Enabled,

    /// Tolerate potential problems but do NOT warn about this mode of operation.
    ///
    /// This setting is for use by tests so that only one copy of expected output
    /// is needed rather than one copy with the warning and one copy without when
    /// testing force enabled vs force disabled.
    #[cfg(test)]
    Testing,
}
impl ForceMode {
    fn is_enabled(&self) -> bool {
        match self {
            ForceMode::Disabled => false,
            ForceMode::Enabled => true,
            #[cfg(test)]
            ForceMode::Testing => true,
        }
    }
}

impl std::fmt::Display for ForceMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.is_enabled())
    }
}

impl Migrator {
    async fn migrate<IO: FsOps>(
        c_conf_toml_path: &str,
        o_conf_xml_path: &str,
        output_dir_path: &str,
        force: ForceMode,
        io: &IO,
    ) -> anyhow::Result<()> {
        println!("Welcome to ods2cascade.");
        println!();
        println!(
            "This tool will generate files and instructions that you can use to configure Cascade to match the setup of an existing OpenDNSSEC deployment."
        );
        println!();
        println!(
            "NOTE: This tool will NOT modify your existing OpenDNSSEC or Cascade installation."
        );
        println!();
        println!("Provided inputs:");
        println!("  - OpenDNSSEC config file: {o_conf_xml_path}");
        println!("  - Cascade config file   : {c_conf_toml_path}");
        println!("  - Output directory      : {output_dir_path}");
        println!("  - Force mode enabled    : {force}");
        println!();

        if io.exists(output_dir_path)? {
            bail!(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("Output directory '{output_dir_path}' already exists"),
            ));
        }

        println!("Gathering inputs and generating outputs:");
        println!();

        let dbg_dir = format!("{output_dir_path}/debug");
        let chb_dir = format!("{output_dir_path}/cascade-hsm-bridge");

        println!("Loading {c_conf_toml_path}...");
        let toml = io.read_to_string(c_conf_toml_path)?;
        let c_conf_spec: cascade_cfg::file::Spec = toml::from_str(&toml)?;
        let mut c_conf = cascade_cfg::Config::default();
        c_conf_spec.parse_into(&mut c_conf);
        let c_pol_dir = c_conf.policy_dir.clone();

        let mut c_cli_args = String::new();
        if let Some(c_remote_control_server) = c_conf.remote_control.servers.first() {
            c_cli_args = format!(
                "--server {}:{}",
                c_remote_control_server.ip(),
                c_remote_control_server.port()
            );
        } else if !force.is_enabled() {
            bail!("Cascade config file should define a remote-control server.");
        }

        println!("Loading {o_conf_xml_path}...");
        let xml = io.read_to_string(o_conf_xml_path)?;
        let o_conf: Configuration = process_xml(&xml)?;
        let mut errors = Vec::<String>::new();

        if o_conf.enforcer.manual_key_generation.is_some() {
            errors.push("<ManualKeyGeneration/>".into());
        }
        if parse_ods_ts(&o_conf.enforcer.automatic_key_generation_period) > 0 {
            errors.push("<AutomaticKeyGenerationPeriod/>".into());
        }
        if o_conf.enforcer.delegation_signer_submit_command.is_some() {
            errors.push("<DelegationSignerSubmitCommand/>".into());
        }
        if o_conf.enforcer.delegation_signer_retract_command.is_some() {
            errors.push("<DelegationSignerRetractCommand/>".into());
        }
        if o_conf
            .signer
            .as_ref()
            .and_then(|s| s.notify_command.as_ref())
            .is_some()
        {
            errors.push("<NotifyCommand/>".into());
        }
        if o_conf
            .signer
            .as_ref()
            .and_then(|s| s.privileges.as_ref())
            .and_then(|p| p.directory.as_ref())
            .is_some()
        {
            errors.push("<Signer><Privileges><Directory>".into());
        }

        // Check for HSM configuration issues.
        for o_repo in &o_conf.repository_list.repositories {
            if o_repo.pin.is_none() {
                errors.push(format!(
                    "Missing <PIN/> in ODS HSM repository '{}'",
                    o_repo.name
                ));
            }
            if o_repo.capacity.is_some() {
                errors.push(format!(
                    "<Capacity/> in ODS HSM repository '{}'",
                    o_repo.name
                ));
            }
            if o_repo.skip_public_key.is_some() {
                errors.push(format!(
                    "<SkipPublicKey/> in ODS HSM repository '{}'",
                    o_repo.name
                ));
            }
            if o_repo.allow_extraction.is_some() {
                errors.push(format!(
                    "<AllowExtraction/> in ODS HSM repository '{}'",
                    o_repo.name
                ));
            }
        }

        println!("Loading {}...", o_conf.common.policy_file);
        let xml = io.read_to_string(&o_conf.common.policy_file)?;
        let o_kasps: KASP = process_xml(&xml)?;

        if o_kasps.policies.is_empty() {
            return Err(MigrateError::KaspPolicySetIsEmpty.into());
        }

        // Check for unsupported policy settings.
        for o_kasp in &o_kasps.policies {
            let o_kasp_name = &o_kasp.name;
            if o_kasp.passthrough.is_some() {
                errors.push(format!("<Passthrough/> in ODS KASP policy '{o_kasp_name}'"));
            }
            if parse_ods_ts(&o_kasp.signatures.resign) > 0 {
                errors.push(format!(
                    "<Resign/> aka incremental signing in ODS KASP policy '{o_kasp_name}'"
                ));
            }
            if o_kasp.keys.share_keys.is_some() {
                errors.push(format!("<ShareKeys/> in ODS KASP policy '{o_kasp_name}'"));
            }
            if matches!(&o_kasp.keys.purge, Some(d) if parse_ods_ts(d) > 0) {
                errors.push(format!(
                    "<Purge> duration larger than zero in ODS KASP policy '{o_kasp_name}'"
                ));
            }

            let mut key_alg = None;
            for ksk in &o_kasp.keys.ksks {
                if key_alg.is_none() {
                    key_alg = Some(ksk.algorithm.clone());
                } else if let Some(key_alg) = &key_alg
                    && key_alg != &ksk.algorithm
                {
                    errors.push(format!(
                        "Mixed key algorithms in ODS KASP policy '{o_kasp_name}': {} (len {}) != {} (len {})",
                        key_alg.value, key_alg.length, ksk.algorithm.value, ksk.algorithm.length
                    ));
                }
                if ksk.standby.is_some() {
                    errors.push(format!(
                        "<Standby/> for KSK in ODS KASP policy '{o_kasp_name}'"
                    ));
                }
                if ksk.rfc5011.is_some() {
                    errors.push(format!(
                        "<RFC5011/> for KSK in ODS KASP policy '{o_kasp_name}"
                    ));
                }
                match &ksk.ksk_roll_type {
                    None | Some(KskRollType::KskDoubleSignature) => { /* Supported */ }
                    Some(typ) => {
                        errors.push(format!(
                            "<KskRollType> {typ:?} for KSK in ODS KASP policy '{o_kasp_name}'"
                        ));
                    }
                }
            }

            for zsk in &o_kasp.keys.zsks {
                if key_alg.is_none() {
                    key_alg = Some(zsk.algorithm.clone());
                } else if let Some(key_alg) = &key_alg
                    && key_alg != &zsk.algorithm
                {
                    errors.push(format!(
                        "Mixed key algorithms in ODS KASP policy '{o_kasp_name}': {} (len {}) != {} (len {})",
                        key_alg.value, key_alg.length, zsk.algorithm.value, zsk.algorithm.length
                    ));
                }
                if zsk.standby.is_some() {
                    errors.push(format!(
                        "<Standby/> for ZSK in ODS KASP policy '{o_kasp_name}'"
                    ));
                }
                match &zsk.zsk_roll_type {
                    None | Some(ZskRollType::ZskPrePublication) => { /* Supported */ }
                    Some(typ) => {
                        errors.push(format!(
                            "<ZskRollType/>{typ:?} for ZSK in ODS KASP policy '{o_kasp_name}'"
                        ));
                    }
                }
            }

            for csk in &o_kasp.keys.csks {
                if key_alg.is_none() {
                    key_alg = Some(csk.algorithm.clone());
                } else if let Some(key_alg) = &key_alg
                    && key_alg != &csk.algorithm
                {
                    errors.push(format!(
                        "Mixed key algorithms in ODS KASP policy '{o_kasp_name}': {} (len {}) != {} (len {})",
                        key_alg.value, key_alg.length, csk.algorithm.value, csk.algorithm.length
                    ));
                }
                if csk.standby.is_some() {
                    errors.push(format!(
                        "<Standby/> for CSK in ODS KASP policy '{o_kasp_name}'"
                    ));
                }
                if csk.rfc5011.is_some() {
                    errors.push(format!(
                        "<RFC5011/> for CSK in ODS KASP policy '{o_kasp_name}"
                    ));
                }
                match &csk.csk_roll_type {
                    None => { /* Supported */ }
                    Some(typ) => {
                        errors.push(format!(
                            "<CskRollType> {typ:?} for CSK in ODS KASP policy '{o_kasp_name}'"
                        ));
                    }
                }
            }
        }

        if !errors.is_empty() {
            if force.is_enabled() {
                for error in &errors {
                    eprintln!(
                        "WARNING: Force mode enabled: Ignoring lack of support by Cascade for '{error}'."
                    );
                }
            } else {
                return Err(MigrateError::NotYetSupportedByCascade(errors).into());
            }
        }

        let o_zones_path = PathBuf::from_str(&o_conf.enforcer.working_directory)?;
        let o_zones_path = o_zones_path.join("zones.xml");
        println!("Loading {}...", o_zones_path.display());
        let xml = io.read_to_string(&o_zones_path)?;
        let o_zone_list: ZoneList = process_xml(&xml)?;

        // Verify that we can connect to the Enforcer database.
        let mut db_conn = DbConn::new(&o_conf.enforcer.datastore.datastore, io).await?;
        let db_version = db_conn.db_version().await?;
        println!("Found Enforcer database version: {}", db_version.version);

        // Verify that the set of database zones matches the set of zones.xml zones.
        let zones_file_zone_names = o_zone_list
            .zones
            .iter()
            .map(|z| z.name.clone())
            .collect::<BTreeSet<_>>();
        let db_zones = db_conn.zones().await?;
        let db_zone_names = db_zones
            .iter()
            .map(|z| z.name.clone())
            .collect::<BTreeSet<_>>();
        let diff: Vec<_> = db_zone_names.difference(&zones_file_zone_names).collect();
        if !diff.is_empty() {
            let mut err = "The set of zones defined in the Enforcer zones.xml file differs to that of the Enforcer database:\n".to_string();
            err.push_str("  Database :");
            for zone_name in db_zone_names {
                err.push(' ');
                err.push_str(&zone_name);
            }
            err.push('\n');
            err.push_str("  zones.xml:");
            for zone_name in zones_file_zone_names {
                err.push(' ');
                err.push_str(&zone_name);
            }
            err.push('\n');
            return Err(MigrateError::InconsistentState(err).into());
        }

        // Verify that all of the signconf XML files have been written to disk.
        let db_zones_pending_signconf_write = db_zones
            .iter()
            .filter(|z| z.signconf_needs_writing)
            .map(|z| z.name.clone())
            .collect::<Vec<_>>();
        if !db_zones_pending_signconf_write.is_empty() {
            let mut err = "One or more zones have the signconfNeedsWriting flag set in the Enforcer database:".to_string();
            for zone_name in db_zones_pending_signconf_write {
                err.push(' ');
                err.push_str(&zone_name);
            }
            return Err(MigrateError::OutdatedState(err).into());
        }

        // (ODS policy name, ODS addns path) -> Cascade policy name
        let mut c_pol_name_by_o_pol_name_plus_addns_path =
            BTreeMap::<(String, Option<String>), String>::new();

        // ODS addns path -> ODS parsed Adapter
        let mut o_adapter_by_addns_path = BTreeMap::<String, Adapter>::new();

        // ODS zone name -> ODS addns path
        let mut o_addns_path_by_o_zone_name = BTreeMap::<String, String>::new();

        // Cascade policy name -> Cascade policy
        let mut c_pol_by_c_pol_name = BTreeMap::<String, VersionedSpec>::new();

        // ODS zone name -> ODS signed zone output path
        let _o_signed_zone_output_paths_by_zone_name = BTreeMap::<String, String>::new();

        // ODS zone name -> Details of keys to import into Cascade.
        let mut c_keys_to_import_by_zone_name = BTreeMap::<String, Vec<KeyToImport>>::new();

        // Does ODS have at least one zone which it writes to disk rather than
        // serves via XFR?
        let mut o_writes_signed_zones_to_disk = false;

        // Does ODS use non-zero jitter?
        let mut o_uses_jitter = false;

        // Does ODS use a non-default denial validity period?
        let mut o_uses_non_default_denial_validity = false;

        // Does ODS use a non zero NSEC3 TTL?
        let mut o_uses_non_zero_nsec3_ttl = false;

        // Does ODS uses NSEC3 re-salting?
        let mut o_uses_nsec3_re_salting = false;

        // Does ODS use a non-SHA1 NSEC3 hash algorithm?
        let mut o_uses_non_sha1_nsec3_hash_alg = false;

        // Does ODS use non BCP NSEC3 parameters?
        let mut o_uses_non_bcp_nsec3_params = false;

        // Does ODS restrict outbound XFR?
        let mut o_restricts_outbound_xfr = false;

        // Does ODS use TSIG keys to restrict inbound or outbound access?
        let mut o_uses_tsig = false;

        // Does ODS use safety margins?
        let mut o_uses_retire_safety = false;
        let mut o_uses_publish_safety = false;

        // Does ODS use a syslog facility?
        let o_uses_syslog_facility = if let Some(logging) = &o_conf.common.logging {
            logging.syslog.is_some()
        } else {
            false
        };

        // Does ODS warn about rollovers ahead of time?
        let o_uses_rollover_notifications = o_conf.enforcer.rollover_notification.is_some();

        // Does ODS control the number of threads used?
        let o_uses_thread_count = if let Some(signer) = &o_conf.signer
            && (signer.worker_threads.is_some() || signer.signer_threads.is_some())
        {
            true
        } else {
            false
        };

        // Does at least one ODS policy define keys of the same algorithm
        // but different length, and did we thus choose to use the strongest
        // (longest) key length for generation of future keys?
        let mut o_key_len_upgraded = false;

        // Does at least one ODS policy define multiple keys of the same
        // type (KSK, ZSK, CSK) and thus did we ignore keys (as Cascade only
        // supports a single KSK/ZSK pair or a single CSK key per policy)?
        let mut o_extra_keys_ignored = false;

        // So for each combination of ODS policy and zone output adapter we need
        // a different Cascade policy.
        //
        // Cascade zone -> source (like ODS input adapter)
        // Cascade zone -> policy -> server.outbound (like ODS output adapter)
        // To add a Cascade zone for an ODS zone it needs a policy.
        // That policy will be zone specific regarding its output adapter.
        //
        // o_zone_list.zones each have a policy name and an output adapter.
        // If that output adapter is of type DNS it will refer to an addns.xml
        // file. We load those files and index them by their addns.xml path.
        // If the combination of zone policy name and optional output addns.xml
        // path has not yet been seen, create a policy name for it.
        // If there is no output addns.xml path, use the ODS policy name as the
        // Cascade policy name.
        // If there *is* an output addns.xml path, use the ODS policy name plus
        // a hash of the addns.xml path as the Cascade policy name.
        for o_zone in &o_zone_list.zones {
            // Process the output adapter, loading any addns.xml file referred
            // to and returning its path if one were specified.
            process_adapter(
                &o_zone.adapters.output.adapter,
                &mut o_adapter_by_addns_path,
                io,
            )?.and_then(|o_addns_path| {
                // This zone has an ODS output adapter of type DNS with zone
                // transfer settings defined via an addns.xml file. Confusingly
                // the ODS addns.rnc XML schema file defines that the Outbound
                // element is optional, but if not specified ODS will refuse XFR
                // requests for the zone, but also won't have written the signed
                // zone to a file, presumably making it useless to sign the zone.
                if let Some(adapter) = o_adapter_by_addns_path.get(&o_addns_path) {
                    let Some(outbound) = &adapter.dns.outbound else
                    {
                        eprintln!("Zone '{}' will be ignored as it has output adapter type DNS but lacks an Outbound configuration and thus will never be written to disk or served via XFR.", o_zone.name);
                        return None;
                    };

                    if outbound.provide_transfer.is_some() {
                        o_restricts_outbound_xfr = true;
                    }

                    o_uses_tsig |= !adapter.dns.tsig.is_empty();
                }

                // Remember the mapping of zone name to output addns path.
                o_addns_path_by_o_zone_name.insert(o_zone.name.clone(), o_addns_path.clone());

                // This zone uses a DNS output adapter. Generate a hashed policy
                // name for Cascade.
                let o_pol_name = o_zone.policy.clone();
                let mut hasher = std::hash::DefaultHasher::new();
                o_addns_path.hash(&mut hasher);
                let hash = hasher.finish().to_string();
                let c_pol_name = sanitize_filename::sanitize(format!("{o_pol_name}-{hash}"));

                // Remember the Cascade policy name for this combination of ODS
                // policy name name and addns path.
                let key = (o_pol_name, Some(o_addns_path));

                c_pol_name_by_o_pol_name_plus_addns_path.insert(key, c_pol_name) //.clone())
            })
            .or_else(|| {
                // This zone was NOT configured in ODS with zone transfer settings
                // and so it must be written by ODS to disk when signed.
                // Remember the Cascade policy name for this ODS policy name.
                o_writes_signed_zones_to_disk = true;
                let o_pol_name = o_zone.policy.clone();
                let o_pol_name = sanitize_filename::sanitize(o_pol_name);
                let key = (o_pol_name.clone(), None);
                c_pol_name_by_o_pol_name_plus_addns_path.insert(key, o_pol_name)
            });

            // Process the input adapter, loading any addns.xml file referred
            // to and returning its path if one were specified.
            if let Some(o_addns_path) = process_adapter(
                &o_zone.adapters.input.adapter,
                &mut o_adapter_by_addns_path,
                io,
            )? && let Some(adapter) = o_adapter_by_addns_path.get(&o_addns_path)
            {
                o_uses_tsig |= !adapter.dns.tsig.is_empty();
            }
        }

        if o_uses_tsig {
            if force.is_enabled() {
                eprintln!("Force mode enabled: Ignoring lack of support by Cascade for 'TSIG'");
            } else {
                return Err(MigrateError::NotYetSupportedByCascade(vec!["TSIG".into()]).into());
            }
        }

        if c_pol_name_by_o_pol_name_plus_addns_path.is_empty() {
            return Err(MigrateError::OnlyUnusedKaspPoliciesFound.into());
        }

        io.create_dir(output_dir_path)?;
        io.create_dir(format!("{output_dir_path}/policies"))?;
        io.create_dir(&dbg_dir)?;
        io.create_dir(&chb_dir)?;

        io.dbg_to_file(&c_conf, "cascade_conf", &dbg_dir)?;
        io.dbg_to_file(&o_conf, "ods_conf", &dbg_dir)?;
        io.dbg_to_file(&o_kasps, "ods_kasp", &dbg_dir)?;
        io.dbg_to_file(&o_zone_list, "ods_zone_list", &dbg_dir)?;
        io.dbg_to_file(&o_adapter_by_addns_path, "ods_addns", &dbg_dir)?;
        io.dbg_to_file(
            &o_addns_path_by_o_zone_name,
            "o2c_zone_name_to_addns_path",
            &dbg_dir,
        )?;
        io.dbg_to_file(
            &c_pol_name_by_o_pol_name_plus_addns_path,
            "o2c_ods_policy_name_and_addns_path_to_cascade_policy_name",
            &dbg_dir,
        )?;

        // Generate cascade-hsm-bridge configuration fragments.
        let mut chb_conf_paths = vec![];
        for o_repo in &o_conf.repository_list.repositories {
            let lib_path = PathBuf::from_str(&o_repo.module);
            let lib_path = match lib_path {
                Ok(path) => path,
                Err(err) if force.is_enabled() => {
                    eprintln!(
                        "Force mode enabled: Mapping invalid PKCS#11 module path '{}' to '/dev/null': {err}",
                        o_repo.module
                    );
                    // We have to return something that is likely to be a
                    // valid PathBuf as that is needed in Pkcs11Config below.
                    PathBuf::from_str("/dev/null").unwrap()
                }
                Err(err) => {
                    bail!("Invalid PKCS#11 module path '{}': {err}", o_repo.module);
                }
            };
            let hsm_name = sanitize_filename::sanitize(&o_repo.name);
            let out_path = format!("{chb_dir}/{hsm_name}.toml");
            println!("Generating '{out_path}'...");

            let mut daemon = cascade_hsm_bridge_cfg::v1::DaemonConfig::default();
            daemon.log.level = cascade_hsm_bridge_cfg::v1::LogLevel::Warning;
            daemon.log.target = cascade_hsm_bridge_cfg::v1::LogTarget::Syslog;
            daemon.daemonize = true;

            // TODO: Add chroot support to cascade-hsm-bridge and supply privileges.directory.
            if let Some(Privileges {
                user: Some(user),
                group,
                ..
            }) = o_conf.signer.as_ref().and_then(|c| c.privileges.as_ref())
            {
                let user_id = UserId::from_str(user);
                let user_id = match user_id {
                    Ok(user_id) => user_id,
                    Err(err) if force.is_enabled() => {
                        eprintln!(
                            "Force mode enabled: Mapping invalid signer user ID '{user}' to root: {err}",
                        );
                        // We have to return something that is likely to be a
                        // valid user as that is needed by daemon.identity..
                        UserId::from_str("root").unwrap()
                    }
                    Err(err) => {
                        bail!("Invalid signer user ID '{user}': {err}");
                    }
                };
                let group = group.as_ref().unwrap_or(user);
                let group_id = GroupId::from_str(group);
                let group_id = match group_id {
                    Ok(group_id) => group_id,
                    Err(err) if force.is_enabled() => {
                        eprintln!(
                            "Force mode enabled: Mapping invalid signer group ID '{group}' to root: {err}",
                        );
                        // We have to return something that is likely to be a
                        // valid group as that is needed by daemon.identity..
                        GroupId::from_str("root").unwrap()
                    }
                    Err(err) => {
                        bail!("Invalid signer group ID '{group}': {err}");
                    }
                };
                daemon.identity = Some((user_id, group_id));
            }

            let pkcs11 = cascade_hsm_bridge_cfg::v1::Pkcs11Config { lib_path };

            let cascade_hsm_bridge_conf =
                cascade_hsm_bridge_cfg::Config::V1(cascade_hsm_bridge_cfg::v1::Config {
                    daemon,
                    pkcs11,
                    server: Default::default(),
                });

            let toml = toml::to_string_pretty(&cascade_hsm_bridge_conf)?;
            let mut out_file = io.create(&out_path)?;
            out_file.write_all(toml.as_bytes())?;
            chb_conf_paths.push(out_path);
        }

        // Note: zone_list is the old way of managing zones, more recent versions
        // of OpenDNSSEC prefer to manage zones in the database.

        // Generate Cascade policies based on ODS policy and optional addns.xml
        // output adapter.
        for ((o_pol_name, addns_path), c_pol_name) in &c_pol_name_by_o_pol_name_plus_addns_path {
            print!("Creating Cascade policy '{c_pol_name}' from ODS KASP '{o_pol_name}'...");
            if let Some(addns_path) = &addns_path {
                print!(" and ODS ADDNS '{addns_path}'");
            }
            println!(".");

            let kasp = o_kasps
                .policies
                .iter()
                .find(|p| &p.name == o_pol_name)
                .ok_or_else(|| anyhow!("Missing policy '{o_pol_name}'"))?;

            // Determine the HSM to use for generating new keys in future.
            // Possible cases:
            //   - The OpenDNSSEC KASP key definitions all refer to the same
            //     OpenDNSSEC repository. Use this repository as the HSM to
            //     generate keys with, unless:
            //       - The repository module appears to be SoftHSM in which case
            //         don't use a HSM for future key generation at all as ODS
            //         doesn't support on-disk keys but when using SoftHSM (which
            //         uses OpenSSL cryptography) that has much the same security
            //         guarantee as using the much faster on-disk OpenSSL based
            //         cryptography offered by Cascade.
            //   - The OpenDNSSEC KASP key definitions refer to more than one
            //     OpenDNSSEC repository. Abort, we don't know how to handle this
            //     case. Cascade generates new keys using a single HSM defined in
            //     the policy. it can't generate keys using a different HSM per
            //     key type.
            let mut o_kasp_repos = kasp
                .keys
                .ksks
                .iter()
                .map(|r| &r.repository)
                .chain(kasp.keys.zsks.iter().map(|r| &r.repository))
                .chain(kasp.keys.csks.iter().map(|r| &r.repository))
                .collect::<Vec<_>>();
            o_kasp_repos.dedup();
            o_kasp_repos.sort();

            if o_kasp_repos.len() > 1 {
                bail!(
                    "Policy '{o_pol_name}' refers to more than one HSM repository which is not supported by Cascade."
                );
            }

            let o_repo_name = o_kasp_repos
                .first()
                .ok_or_else(|| anyhow!("Expected at least one HSM repository"))?;
            let Some(o_repo) = o_conf
                .repository_list
                .repositories
                .iter()
                .find(|r| &r.name == *o_repo_name)
            else {
                bail!(
                    "Policy '{o_pol_name}' refers to HSM repository '{o_repo_name}' which is not defined in '{o_conf_xml_path}'"
                );
            };

            // TODO: Re-enable this once Cascade supports adding a zone
            // that uses HSM keys (as all zones imported from OpenDNSSEC do)
            // without also requiring that it generate new keys using that
            // HSM. The underlying dnst keyset functionality *does* support
            // this AFAIK, so this is just an issue with the way Cascade
            // interacts with dnst keyset.
            // let hsm_server_id = if o_repo.module.to_lowercase().contains("softhsm") {
            //     println!(
            //         "  NOTE: Future keys for policy '{o_pol_name}' will be generated on-disk instead of using SoftHSM as they are equally secure but much faster when signing."
            //     );
            //     None
            // } else {
            //     Some(o_repo.name.clone())
            // };
            let hsm_server_id = Some(o_repo.name.clone());

            let o_adapter = addns_path.as_ref().and_then(|addns_path| {
                o_adapter_by_addns_path
                    .get(addns_path)
                    .and_then(|a| a.dns.outbound.as_ref())
            });
            let res = create_cascade_policy(kasp, o_adapter, hsm_server_id.clone())?;
            let c_pol = res.0;
            o_key_len_upgraded |= res.1;
            o_extra_keys_ignored |= res.2;
            let out_path = format!("{output_dir_path}/policies/{c_pol_name}.toml");

            o_uses_jitter |= parse_ods_ts(&kasp.signatures.jitter) > 0;
            o_uses_retire_safety |= parse_ods_ts(&kasp.keys.retire_safety) > 0;
            o_uses_publish_safety |= parse_ods_ts(&kasp.keys.publish_safety) > 0;

            if kasp.signatures.validity.denial != kasp.signatures.validity.default {
                o_uses_non_default_denial_validity = true;
            }
            if let DenialEnum::nsec3(params) = &kasp.denial.denial {
                if matches!(&params.ttl, Some(d) if parse_ods_ts(d) > 0) {
                    o_uses_non_zero_nsec3_ttl = true;
                }
                if parse_ods_ts(&params.resalt) > 0 {
                    o_uses_nsec3_re_salting = true;
                }
                if params.hash.algorithm != 1 {
                    o_uses_non_sha1_nsec3_hash_alg = true;
                }
                if params.hash.iterations != 0
                    || u8::from_str(&params.hash.salt.length).unwrap() > 0
                    || !params.hash.salt.salt.is_empty()
                {
                    o_uses_non_bcp_nsec3_params = true;
                }
            }

            let toml = toml::to_string_pretty(&c_pol)?;
            let mut file = io.create(out_path)?;
            file.write_all(toml.as_bytes())?;
            c_pol_by_c_pol_name.insert(c_pol_name.to_string(), c_pol);
        }

        // Collect the details of keys to import per zone.
        for zone in &o_zone_list.zones {
            let db_zone = db_zones
                .iter()
                .find(|z| z.name == zone.name)
                .expect("The zone must exist in the DB as we checked this already");

            let xml = io.read_to_string(&db_zone.signconf_path)?;
            let sign_conf: SignerConfiguration = process_xml(&xml)?;
            let safe_zone_name = sanitize_filename::sanitize(&zone.name);
            io.dbg_to_file(&sign_conf, &format!("sign_conf_{safe_zone_name}"), &dbg_dir)?;

            // Extract the KSK and ZSK keys that have <Publish/> set.
            // TODO: Add support for keys with no locator but with a
            // resource_record field set instead?
            let mut keys_to_import = vec![];
            for key in &sign_conf.zone.keys.keys {
                if key.publish.is_some()
                    && let Some(locator) = &key.locator
                {
                    let flags = u16::from_str(&key.flags.value).unwrap();
                    let algorithm = u8::from_str(&key.algorithm.value).unwrap();
                    let key_type = match (key.ksk, key.zsk) {
                        (None, None) => None,
                        (None, Some(_)) => Some(KeyType::Zsk),
                        (Some(_), None) => Some(KeyType::Ksk),
                        (Some(_), Some(_)) => Some(KeyType::Csk),
                    };

                    if let Some(key_type) = key_type {
                        keys_to_import.push(KeyToImport {
                            locator: locator.clone(),
                            flags,
                            algorithm,
                            key_type,
                        });
                    }
                }
            }

            if !keys_to_import.is_empty() {
                c_keys_to_import_by_zone_name.insert(zone.name.clone(), keys_to_import);
            }
        }

        // Output `cascade` commands for the user to run.
        println!("Generating '{output_dir_path}/commands.sh'...");
        let cmd_file_path = format!("{output_dir_path}/commands.sh");
        let mut cmd_file = io.create(&cmd_file_path)?;

        let c_user = match c_conf.daemon.identity.as_ref().map(|id| id.0.to_string()) {
            Some(username) => username,
            None => {
                // Use the owner of the Cascade config file as the user to grant
                // read access to newly installed Cascade policy files.
                io.owner(c_conf_toml_path)?.ok_or(anyhow!(
                    "Failed to determine ownership of file '{c_conf_toml_path}': Cause unknown",
                ))?
            }
        };

        writeln!(
            cmd_file,
            "# Copy the generated policies to the Cascade policy directory."
        )?;
        for c_pol_name in c_pol_by_c_pol_name.keys() {
            writeln!(
                cmd_file,
                "sudo cp {output_dir_path}/policies/{c_pol_name}.toml {c_pol_dir}/"
            )?;
        }

        writeln!(cmd_file)?;
        writeln!(
            cmd_file,
            "# Set the copied policy file ownership and permissions so that Cascade can read the files."
        )?;
        for c_pol_name in c_pol_by_c_pol_name.keys() {
            writeln!(
                cmd_file,
                "sudo chown {c_user} {c_pol_dir}/{c_pol_name}.toml"
            )?;
            writeln!(cmd_file, "sudo chmod u+r {c_pol_dir}/{c_pol_name}.toml")?;
        }

        writeln!(cmd_file)?;
        writeln!(cmd_file, "# Tell Cascade to reload its policy files.")?;
        writeln!(cmd_file, "cascade {c_cli_args} policy reload")?;

        // Output `hsm add` commands for all HSMs.
        // TODO: Should we restrict this to only those HSMs in use?
        for o_repo in &o_conf.repository_list.repositories {
            let hsm_name = sanitize_filename::sanitize(&o_repo.name);
            // The HSM server is wherever cascade-hsm-bridge is running.
            // For OpenDNSSEC it was always effectively localhost, so we
            // output a Cascade command that assumes that cascade-hsm-bridge is
            // likewise available on localhost aka 127.0.0.1.
            writeln!(cmd_file)?;
            writeln!(
                cmd_file,
                "# Tell Cascade that a cascade-hsm-bridge instance named '{hsm_name}' is available at 127.0.0.1."
            )?;
            writeln!(
                cmd_file,
                "cascade {c_cli_args} hsm add --insecure --username {} --password {} {hsm_name} 127.0.0.1",
                o_repo.token_label,
                o_repo.pin.clone().unwrap()
            )?;
        }

        writeln!(cmd_file)?;
        writeln!(
            cmd_file,
            "# Tell Cascade to load and sign our zones using the appropriate policies."
        )?;
        for zone in &o_zone_list.zones {
            let addns_path = o_addns_path_by_o_zone_name.get(&zone.name);
            let Some(c_pol_name) = c_pol_name_by_o_pol_name_plus_addns_path
                .get(&(zone.policy.clone(), addns_path.cloned()))
            else {
                unreachable!()
            };

            let mut source = zone.adapters.input.adapter.path.clone();
            if let Some(o_adapter) = o_adapter_by_addns_path.get(&zone.adapters.input.adapter.path) &&
               let Some(inbound) = &o_adapter.dns.inbound &&
               let Some(rt) = &inbound.request_transfer &&
               // We only support the first source address.
               let Some(remote) = rt.remote.first()
            {
                let port = remote.port.unwrap_or(53);
                let ip_addr = IpAddr::from_str(&remote.address)?;
                source = format!("{ip_addr}:{port}");
            }

            // Construct the `cascade zone add` command to emit.
            let mut cmd =
                format!("cascade {c_cli_args} zone add --policy {c_pol_name} --source {source} ");

            if let Some(keys) = c_keys_to_import_by_zone_name.get(&zone.name) {
                for key in keys {
                    match key.key_type {
                        KeyType::Zsk => cmd += "--import-zsk-kmip ",
                        KeyType::Ksk => cmd += "--import-ksk-kmip ",
                        KeyType::Csk => cmd += "--import-csk-kmip ",
                    }

                    // The signconf has the CKA_ID locator for the key but
                    // doesn't say which ODS HSM repisitory contains the key,
                    // as ODS will just try all known repositories to find
                    // the key. Cascade can't do that so we need to know which
                    // repository it should be in. We get that from the zone
                    // policy.
                    let VersionedSpec::V1(c_pol) = c_pol_by_c_pol_name.get(c_pol_name).unwrap();
                    let hsm_server_id =
                        c_pol.key_manager.generation.hsm_server_id.as_ref().unwrap();

                    // OpenDNSSEC generates public/private keys which both
                    // have the same CKA_ID. KMIP however requires these
                    // two identifiers to be unique. cascade-hsm-bridge handles
                    // this need for uniqueness by suffixing the keys with
                    // _pub and _priv respectively, but usually this mapping
                    // process is invisible to the user of cascade-hsm-bridge as
                    // they only see the generated KMIP IDs, not the internal
                    // CKA_IDs. As in this case the keys were not created
                    // by cascade-hsm-bridge we have to "uniqify" them ourselves
                    // before passing them to Cascade which in turn will pass
                    // them to cascade-hsm-bridge. It may be possible in future to
                    // provide CKA_IDs, but not at the time of writing. See
                    // https://github.com/NLnetLabs/cascade-hsm-bridge/pull/24 for
                    // more information.
                    let public_id = format!("{}_pub", key.locator);
                    let private_id = format!("{}_priv", key.locator);

                    cmd += &format!(
                        "{hsm_server_id} {public_id} {private_id} {} {} ",
                        key.algorithm, key.flags
                    );
                }
            }

            cmd += &zone.name;

            // TODO: Adding the zone can fail if the zone file is readable by
            // the cascaded daemon but not by the cascade CLI, even though the
            // CLI shouldn't need read access to it as it only sends the path
            // to the daemon. It fails when attempting to canonicalize the
            // path to the zone file.
            writeln!(cmd_file, "{cmd}")?;

            cmd_file.flush()?;
        }
        drop(cmd_file);

        // Collect publication interfaces used by OpenDNSSEC.
        let mut o_signer_interfaces = None;

        if let Some(interfaces) = o_conf
            .signer
            .as_ref()
            .map(|signer| &signer.listener.interfaces)
        {
            let non_empty_interfaces = interfaces
                .iter()
                .filter(|i| !i.address.is_empty())
                .map(|i| format!("{}:{}", i.address, i.port))
                .collect::<Vec<String>>();

            if !non_empty_interfaces.is_empty() {
                o_signer_interfaces = Some(non_empty_interfaces);
            }
        }

        let cfg = GenerateReadmeConfig {
            cascade: GenerateReadmeCascadeConfig {
                conf: &c_conf,
                conf_toml_path: c_conf_toml_path,
            },
            cascade_hsm_bridge: GenerateReadmeCascadeHsmBridgeConfig {
                output_dir: &chb_dir,
                conf_paths: &chb_conf_paths,
            },
            opendnssec: GenerateReadmeOpenDnssecConfig {
                conf: &o_conf,
                conf_xml_path: o_conf_xml_path,
                signer_interfaces: &o_signer_interfaces,
                writes_signed_zones_to_disk: o_writes_signed_zones_to_disk,
                uses_jitter: o_uses_jitter,
                uses_non_default_denial_validity: o_uses_non_default_denial_validity,
                uses_non_zero_nsec3_ttl: o_uses_non_zero_nsec3_ttl,
                uses_nsec3_re_salting: o_uses_nsec3_re_salting,
                uses_non_sha1_nsec3_hash_alg: o_uses_non_sha1_nsec3_hash_alg,
                uses_non_bcp_nsec3_params: o_uses_non_bcp_nsec3_params,
                restricts_outbound_xfr: o_restricts_outbound_xfr,
                uses_retire_safety: o_uses_retire_safety,
                uses_publish_safety: o_uses_publish_safety,
                key_len_upgraded: o_key_len_upgraded,
                extra_keys_ignored: o_extra_keys_ignored,
                uses_syslog_facility: o_uses_syslog_facility,
                uses_rollover_notifications: o_uses_rollover_notifications,
                uses_thread_count: o_uses_thread_count,
            },
            output_dir_path,
            cmd_file_path: &cmd_file_path,
            force,
        };
        let readme_md = Self::generate_readme_markdown(cfg, &db_conn).await?;

        let readme_file_path = format!("{output_dir_path}/README.md");
        let mut readme_file = io.create(&readme_file_path)?;
        readme_file.write_all(readme_md.as_bytes())?;
        readme_file.flush()?;
        drop(readme_file);

        println!();
        println!("Gathering of inputs and generation of outputs is complete.");
        println!(
            "Please consult {readme_file_path} which advises how to proceed in order to perform the migration."
        );

        Ok(())
    }

    async fn generate_readme_markdown<'a>(
        cfg: GenerateReadmeConfig<'a>,
        #[allow(unused_variables)] db_conn: &DbConn,
    ) -> anyhow::Result<String> {
        use std::fmt::Write;

        let mut changes = String::new();

        if cfg.opendnssec.writes_signed_zones_to_disk {
            writeln!(
                &mut changes,
                "> - Signed zones will NOT be written to disk. Cascade only supports publication of signed zones via XFR. You will need a secondary nameserver or some other tool receive/fetch new signed zone versions via XFR."
            )?;
        }
        if cfg.opendnssec.uses_non_default_denial_validity {
            writeln!(
                &mut changes,
                "> - Cascade doesn't support <Validity><Denial> != <Validity><Default>"
            )?;
        }
        if cfg.opendnssec.uses_non_zero_nsec3_ttl {
            writeln!(
                &mut changes,
                "> - Cascade doesn't support a non-zero <Denial><NSEC3><TTL> value"
            )?;
        }
        if cfg.opendnssec.uses_nsec3_re_salting {
            writeln!(
                &mut changes,
                "> - Cascade doesn't support <Denial><NSEC3><Resalt>"
            )?;
        }
        if cfg.opendnssec.uses_non_sha1_nsec3_hash_alg {
            writeln!(
                &mut changes,
                "> - Cascade only supports [RFC 5155](https://datatracker.ietf.org/doc/rfc5155/) NSEC3 hashing algorithm 1 (SHA-1). Cascade will use SHA-1 NSEC3 hashing."
            )?;
        }
        if cfg.opendnssec.uses_non_bcp_nsec3_params {
            writeln!(
                &mut changes,
                "> - Cascade only supports [RFC 9276/BCP 236](https://datatracker.ietf.org/doc/rfc9276/) NSEC3 parameter settings: 0 iterations, no salt. Cascade will use BCP iteration and salt settings."
            )?;
        }
        if cfg.opendnssec.uses_jitter {
            writeln!(
                &mut changes,
                "> - Cascade implements incremental signing differently than OpenDNSSEC and as such neither needs nor supports the OpenDNSSEC jitter functionality. Jitter settings will be ignored."
            )?;
        }
        if cfg.opendnssec.restricts_outbound_xfr {
            writeln!(
                &mut changes,
                "> - Cascade doesn't support restricting outbound XFR."
            )?;
        }
        if cfg.opendnssec.uses_retire_safety {
            writeln!(
                &mut changes,
                "> - Cascade handles key state changes differently than OpenDNSSEC and as such specified non-zero <RetireSafety> periods will be ignored."
            )?;
        }
        if cfg.opendnssec.uses_publish_safety {
            writeln!(
                &mut changes,
                "> - Cascade handles key state changes differently than OpenDNSSEC and as such specified non-zero <PublishSafety> periods will be ignored."
            )?;
        }
        if cfg.opendnssec.restricts_outbound_xfr {
            writeln!(
                &mut changes,
                "> - Cascade doesn't support restricting outbound XFR."
            )?;
        }
        if cfg.opendnssec.key_len_upgraded {
            writeln!(
                &mut changes,
                "> - Cascade doesn't support KSK and ZSK with differing lengths in the same policy. Future keys for such policies will be generated with the longest length for the policy."
            )?;
        }
        if cfg.opendnssec.extra_keys_ignored {
            writeln!(
                &mut changes,
                "> - Cascade doesn't support multiple ZSKs, KSKs or CSKs per policy. Only the first key of each type will be used."
            )?;
        }
        if cfg.opendnssec.uses_syslog_facility {
            writeln!(
                &mut changes,
                "> - Cascade doesn't support setting the facility when using syslog logging. Syslog messages will be logged with the 'user' facility."
            )?;
        }
        if cfg.opendnssec.uses_rollover_notifications {
            writeln!(
                &mut changes,
                "> - Cascade doesn't support rollover notifications."
            )?;
        }
        if cfg.opendnssec.uses_thread_count {
            writeln!(
                &mut changes,
                "> - Cascade doesn't support setting signer thread pool size."
            )?;
        }

        if !changes.is_empty() {
            changes = indoc::formatdoc!("## Important differences with Cascade compared to OpenDNSSEC

                > [!WARNING]
                > One or more of your OpenDNSSEC configuration settings is unsupported by or handled differently by Cascade:
                {changes}");
        }

        let mut p = MarkdownWriter::new("#");

        let o_conf_xml_path = cfg.opendnssec.conf_xml_path;
        let c_conf_toml_path = cfg.cascade.conf_toml_path;
        let output_dir_path = cfg.output_dir_path;

        p.writeln(indoc::formatdoc!(
            "
            # How to migrate your OpenDNSSEC instance to Cascade
        "
        ))?;

        if matches!(cfg.force, ForceMode::Enabled) {
            p.writeln(indoc::indoc! {"
            > [!WARNING]
            > Force mode was enabled. This is not advised. The steps provided here will likely fail. Even if they succeed your Cascade instance will likely have limitations and/or different behaviour compared to your OpenDNSSEC instance.
            "})?;
        }

        p.writeln(indoc::formatdoc!("
            This document was generated by `ods2cascade` with the following inputs:
            
              - OpenDNSSEC config file: `{o_conf_xml_path}`
              - Cascade config file   : `{c_conf_toml_path}`
              - Output directory      : `{output_dir_path}`

            It suggests a set of steps and commands that can be used to migrate signing and publishing of DNS zones from OpenDNSSEC to Cascade, using data already gathered from OpenDNSSEC, adjusted for how Cascade works, and written to the specified output directory.
            
            No attempt was made to detect specifics of your system outside of OpenDNSSEC itself, or to adjust to them. For example, you will need to adjust the process to allow for things such as:

              - Use of sudo or not.
              - Use of SELinux or AppArmor.
            
            The end result of following the suggested steps, once adjusted for your particular setup, will be that the OpenDNSSEC process no longer runs, communicates with your HSM, signs or serves zones, instead these will all be handled by Cascade.
            
            Note that there may still be tasks remaining after migration that are specific to your setup, including but not limited to:
            
              - Ensuring that OpenDNSSEC is not started again on next boot but instead Cascade is started.
              - Updating your backup and monitoring procedures.
            
            {changes}
            ## Migration steps
        "))?;

        p.warning("The commands shown below are examples only and require your review and may need adjusting for your setup.")?;
        p.writeln("")?;

        // Notify the user of any Cascade config changes they need to make.
        // TODO: Use https://github.com/NLnetLabs/ods2cascade/pull/36 when/if ready.
        if let Some(o_signer_interfaces) = cfg.opendnssec.signer_interfaces {
            let mut different = cfg.cascade.conf.server.servers.len() == o_signer_interfaces.len();

            // Determine if the user has already correctly configured
            // Cascade to match the listener settings of OpenDNSSEC.
            if !different {
                for c_server in &cfg.cascade.conf.server.servers {
                    let c_server = c_server.addr().to_string();
                    if !o_signer_interfaces.contains(&c_server) {
                        different = true;
                        break;
                    }
                }
            }

            if different {
                // TODO: This is brittle as it assumes what the TOML for the
                // Cascade config file should look like, but we can't do better at
                // present, see PR #36 for more info.
                p.println(format!("Configure Cascade to publish on the same interfaces as the OpenDNSSEC Signer by setting [server].servers in {c_conf_toml_path} to:"))?;
                p.println("  [server]")?;
                p.println(format!("  servers = [{}]", o_signer_interfaces.join(",")))?;
                p.next_step()?;
            }
        } else if cfg.cascade.conf.server.servers.is_empty() {
            p.println("Configure Cascade to publish on a UDP+TCP interface.")?;
            p.println("This is needed because unlike OpenDNSSEC, Cascade always makes signed zones available via XFR for secondary nameservers.")?;
            p.println("")?;
            p.println(format!(
                "This can be done using the `servers` setting in `{c_conf_toml_path}`."
            ))?;
            p.println("")?;
            p.code_block(
                "toml",
                indoc::indoc! {r#"
                [server]
                servers = ["0.0.0.0:53"]"#},
            )?;
            p.next_step()?;
        }

        if cfg.opendnssec.writes_signed_zones_to_disk {
            // OpenDNSSEC was not configured to serve XFR. It must therefore have
            // been writing signed zones to files on disk.
            p.println("Deploy a secondary nameserver.")?;
            p.println(
                "Or use some other tool to retrieve signed zones via XFR and write them to disk.",
            )?;
            p.println("This is needed because your OpenDNSSEC instance writes signed zones to disk which Cascade is not yet able to do.")?;
        }

        p.next_step()?;
        let have_multiple_k2p_configs = cfg.cascade_hsm_bridge.conf_paths.len() > 1;
        let plural = if have_multiple_k2p_configs { "s" } else { "" };
        p.println(format!(
            "Validate your cascade-hsm-bridge configuration file{plural}."
        ))?;
        let mut validate_cmds = String::new();
        for k2p_conf_path in cfg.cascade_hsm_bridge.conf_paths.iter() {
            // Sudo is not required here as the config file was written by the
            // current user.
            use std::fmt::Write;
            writeln!(
                &mut validate_cmds,
                "cascade-hsm-bridge -c {k2p_conf_path} --check-config"
            )?;
        }
        p.code_block("sh", validate_cmds)?;

        p.next_step()?;
        p.println(format!(
            "Copy the cascade-hsm-bridge configuration file{plural} to the proper location."
        ))?;
        p.note(format!("This should be a location that the cascade-hsm-bridge instance{plural} will have read access to."))?;
        p.println("")?;
        if !have_multiple_k2p_configs
            && let Some(signer) = cfg.opendnssec.conf.signer.as_ref()
            && let Some(Privileges {
                user: Some(user), ..
            }) = &signer.privileges
        {
            p.note(format!(
                    "Your cascade-hsm-bridge instance will run as user '{user}' thus the cascade-hsm-bridge configuration file should be readable by this user."
                ))?;
            p.println("")?;
        }
        // TODO: Should the copied files be chown'd to the cascade-hsm-bridge user?
        p.code_block(
            "sh",
            format!(
                "sudo cp {}/*.toml /etc/cascade-hsm-bridge/",
                cfg.cascade_hsm_bridge.output_dir
            ),
        )?;

        if have_multiple_k2p_configs {
            p.next_step()?;
            p.println("Create additional cascade-hsm-bridge systemd units.")?;
            p.println(indoc::indoc!{"
                If using systemd to control cascade-hsm-bridge you will need to create separate cascade-hsm-bridge units for each of the following cascade-hsm-bridge configuration files.
                Each systemd cascade-hsm-bridge unit should invoke kmi2pkcs11 with `--config` specifying its own kmi2pkcs11 configuration file.
            "})?;
            for k2p_conf_path in cfg.cascade_hsm_bridge.conf_paths {
                let file_name = Path::new(&k2p_conf_path).file_name().unwrap();
                p.println(format!(
                    "  - `/etc/cascade-hsm-bridge/{}`",
                    file_name.to_str().unwrap()
                ))?;
            }
        }

        p.next_step()?;
        p.println("Stop OpenDNSSEC.")?;
        p.warning("Executing this command will SHUTDOWN your OpenDNSSEC instance.")?;
        p.println("")?;
        // TODO: Is root the correct user or should we use -u ods or something
        // here?
        p.code_block("sh", "sudo ods-control stop")?;

        p.next_step()?;
        if have_multiple_k2p_configs {
            p.println("Start cascade-hsm-bridge once for each HSM to be connected to.")?;
            p.println("If using systemd to control cascade-hsm-bridge, start each of the cascade-hsm-bridge units that you created above.")?;
        } else {
            p.println("Start cascade-hsm-bridge.")?;
            p.println("If using systemd:")?;
            p.code_block("sh", "sudo systemctl start cascade-hsm-bridge")?;
        }
        p.println("Otherwise:")?;
        let mut start_cmds = String::new();
        for k2p_conf_path in cfg.cascade_hsm_bridge.conf_paths {
            let file_name = Path::new(&k2p_conf_path).file_name().unwrap();
            use std::fmt::Write;
            writeln!(
                &mut start_cmds,
                "sudo cascade-hsm-bridge -c /etc/cascade-hsm-bridge/{}",
                file_name.to_str().unwrap()
            )?;
        }
        p.code_block("sh", start_cmds)?;

        // TODO: Tell the user to invoke `cascade-hsm-bridge --test-hsm` or
        // equivalent here when such functionality becomes available.

        p.next_step()?;
        p.println("Validate your Cascade configuration.")?;
        // TODO: Should this check be run as the cascade user?
        p.code_block(
            "sh",
            format!("sudo cascaded -c {c_conf_toml_path} --check-config"),
        )?;

        p.next_step()?;
        p.println("Start Cascade.")?;
        p.code_block("sh", "sudo systemctl start cascaded")?;
        p.println("OR")?;
        p.code_block("sh", format!("sudo cascaded -c {c_conf_toml_path}"))?;

        p.next_step()?;
        p.println("Review the generated commands that will be used to configure Cascade.")?;
        p.code_block("sh", format!("less {}", cfg.cmd_file_path))?;

        p.next_step()?;
        p.println("Execute the generated commands to configure Cascade.")?;
        p.warning(format!("This step will cause zones to be added and signed. If you have a lot of zones or very large zones this could use a lot of CPU and/or memory. Please review the commands in `{}` before executing the script.", cfg.cmd_file_path))?;
        p.println("")?;
        p.code_block("sh", format!("sh -ex {}", cfg.cmd_file_path))?;

        #[cfg(not(test))]
        if matches!(db_conn, DbConn::MySQL(_)) {
            p.next_step()?;
            p.println("(optional) Retire the OpenDNSSEC MySQL database instance.")?;
            p.println("If the MySQL database was only used by OpenDNSSEC you may no longer need it after switching to Cascade and could consider backing it up and retiring it.")?;
        }

        p.last_step()?;

        Ok(p.into())
    }
}

struct MarkdownWriter {
    step_idx: usize,
    step_start: bool,
    buf: String,
    heading: String,
}

impl MarkdownWriter {
    fn new<T: Into<String>>(heading: T) -> Self {
        Self {
            step_idx: 1,
            step_start: true,
            buf: String::new(),
            heading: heading.into(),
        }
    }

    fn writeln<T: Display>(&mut self, msg: T) -> Result<(), std::fmt::Error> {
        use std::fmt::Write;
        writeln!(&mut self.buf, "{}", msg)
    }

    fn code_block<T: Display>(&mut self, lang: &str, cmd: T) -> Result<(), std::fmt::Error> {
        use std::fmt::Write;
        indoc::writedoc!(
            &mut self.buf,
            "
            E.g.
            ```{lang}
            {}
            ```
            ",
            cmd.to_string().trim_end()
        )
    }

    fn note<T: Display>(&mut self, msg: T) -> Result<(), std::fmt::Error> {
        use std::fmt::Write;
        indoc::writedoc!(
            &mut self.buf,
            "
            > [!NOTE]
            > {msg}
            "
        )
    }

    fn warning<T: Display>(&mut self, msg: T) -> Result<(), std::fmt::Error> {
        use std::fmt::Write;
        indoc::writedoc!(
            &mut self.buf,
            "
            > [!WARNING]
            > {msg}
            "
        )
    }

    fn println<T: Display>(&mut self, msg: T) -> Result<(), std::fmt::Error> {
        use std::fmt::Write;
        if self.step_start {
            writeln!(&mut self.buf, "{} {}. {}", self.heading, self.step_idx, msg)?;
            writeln!(&mut self.buf)?;
            self.step_start = false;
        } else {
            writeln!(&mut self.buf, "{msg}")?;
        }
        Ok(())
    }

    fn next_step(&mut self) -> std::io::Result<()> {
        self.buf += "\n";
        self.step_idx += 1;
        self.step_start = true;
        Ok(())
    }

    fn last_step(&mut self) -> std::io::Result<()> {
        self.next_step()
    }

    fn into(self) -> String {
        self.buf
    }
}

struct GenerateReadmeConfig<'a> {
    cascade: GenerateReadmeCascadeConfig<'a>,
    cascade_hsm_bridge: GenerateReadmeCascadeHsmBridgeConfig<'a>,
    opendnssec: GenerateReadmeOpenDnssecConfig<'a>,
    output_dir_path: &'a str,
    cmd_file_path: &'a str,
    force: ForceMode,
}

struct GenerateReadmeCascadeConfig<'a> {
    conf: &'a cascade_cfg::Config,
    conf_toml_path: &'a str,
}

struct GenerateReadmeCascadeHsmBridgeConfig<'a> {
    output_dir: &'a str,
    conf_paths: &'a [String],
}

struct GenerateReadmeOpenDnssecConfig<'a> {
    conf: &'a Configuration,
    conf_xml_path: &'a str,
    signer_interfaces: &'a Option<Vec<String>>,
    writes_signed_zones_to_disk: bool,
    uses_jitter: bool,
    uses_non_default_denial_validity: bool,
    uses_non_zero_nsec3_ttl: bool,
    uses_nsec3_re_salting: bool,
    uses_non_sha1_nsec3_hash_alg: bool,
    uses_non_bcp_nsec3_params: bool,
    restricts_outbound_xfr: bool,
    uses_retire_safety: bool,
    uses_publish_safety: bool,
    key_len_upgraded: bool,
    extra_keys_ignored: bool,
    uses_syslog_facility: bool,
    uses_rollover_notifications: bool,
    uses_thread_count: bool,
}

fn process_adapter<IO: FsOps>(
    adapter: &crate::schema::xml::zone_list::Adapter,
    addns_paths_to_adapters: &mut BTreeMap<String, Adapter>,
    io: &IO,
) -> anyhow::Result<Option<String>> {
    match adapter._type.as_str() {
        "File" => {
            // Zone file, do not load it.
            Ok(None)
        }
        "DNS" => {
            // addns.xml, load it.
            let path = adapter.path.clone();
            if !addns_paths_to_adapters.contains_key(&path) {
                println!("Loading {path}...");
                let xml = io.read_to_string(&path)?;
                let adapter: Adapter = process_xml(&xml)?;
                addns_paths_to_adapters.insert(path.clone(), adapter);
            }
            Ok(Some(path))
        }
        other => Err(anyhow!("Unsupported adapter type '{other}'")),
    }
}

fn process_xml<'de, T: Deserialize<'de>>(xml: &'de str) -> Result<T, DeError> {
    quick_xml::de::from_str(xml)
}

#[rustfmt::skip]
pub fn eq_excluding_length(lhs: &cascade_policy::v1::KeyGenerationParametersSpec, rhs: &KeyGenerationParametersSpec) -> bool {
    matches!(
        (lhs, rhs),
        (KeyGenerationParametersSpec::RsaSha256(_),    KeyGenerationParametersSpec::RsaSha256(_))    |
        (KeyGenerationParametersSpec::RsaSha512(_),    KeyGenerationParametersSpec::RsaSha512(_))    |
        (KeyGenerationParametersSpec::EcdsaP256Sha256, KeyGenerationParametersSpec::EcdsaP256Sha256) |
        (KeyGenerationParametersSpec::EcdsaP384Sha384, KeyGenerationParametersSpec::EcdsaP384Sha384) |
        (KeyGenerationParametersSpec::Ed25519,         KeyGenerationParametersSpec::Ed25519)         |
        (KeyGenerationParametersSpec::Ed448,           KeyGenerationParametersSpec::Ed448)
    )
}

pub fn key_length(key: &KeyGenerationParametersSpec) -> Option<u16> {
    match key {
        KeyGenerationParametersSpec::RsaSha256(len)
        | KeyGenerationParametersSpec::RsaSha512(len) => Some(*len),
        KeyGenerationParametersSpec::EcdsaP256Sha256
        | KeyGenerationParametersSpec::EcdsaP384Sha384
        | KeyGenerationParametersSpec::Ed25519
        | KeyGenerationParametersSpec::Ed448 => None,
    }
}

// First return bool: true if keys of different length but same algorithm were
// found and thus the longest (strongest) was chosen.
// Second return bool: true if more than one key of the same type (KSK, ZSK,
// CSK) was found.
fn create_cascade_policy(
    kasp: &crate::schema::xml::kasp::Policy,
    output: Option<&Outbound>,
    hsm_server_id: Option<String>,
) -> anyhow::Result<(VersionedSpec, bool, bool)> {
    // NOTE: OpenDNSSEC supports multiple keys per key type (KSK, ZSK, CSK)
    // per policy each having their own algorithm settings. Cascade only
    // supports one key specification per policy. Use the first key found.
    let use_csk = !kasp.keys.csks.is_empty();
    let mut policy_algorithm = None;
    let mut key_length_upgraded = false;
    let extra_keys_ignored =
        kasp.keys.ksks.len() > 1 || kasp.keys.zsks.len() > 1 || kasp.keys.csks.len() > 1;

    let ksk = kasp.keys.ksks.first();
    if let Some(key) = ksk {
        policy_algorithm = Some(alg_to_key_parameters(Key::Ksk(key)));
    }

    let zsk = kasp.keys.zsks.first();
    if let Some(key) = zsk
        && let Some(seen_algorithm) = &policy_algorithm
    {
        // Reject different algorithm as Cascade only supports a single key
        // algorithm per policy.
        let zsk_algorithm = alg_to_key_parameters(Key::Zsk(key));
        if !eq_excluding_length(&zsk_algorithm, seen_algorithm) {
            return Err(MigrateError::NotYetSupportedByCascade(vec![format!(
                "ZSK algorithm ({zsk_algorithm}) != KSK algorithm ({seen_algorithm})"
            )])
            .into());
        } else {
            // Accept same algorithm, and if different key length prefer the
            // longest (strongest) length.
            let this_key_length = key_length(&zsk_algorithm);
            let seen_key_length = key_length(seen_algorithm);
            key_length_upgraded |= this_key_length != seen_key_length;
            if this_key_length > seen_key_length {
                policy_algorithm = Some(zsk_algorithm);
            }
        }
    }

    let csk = kasp.keys.csks.first();
    if let Some(key) = csk {
        if policy_algorithm.is_some() {
            return Err(MigrateError::NotYetSupportedByCascade(vec![
                "Cannot use CSK at the same time as KSK/ZSK".into(),
            ])
            .into());
        }
        policy_algorithm = Some(alg_to_key_parameters(Key::Csk(key)));
    }

    let mut send_notify_to = vec![];
    if let Some(output) = output
        && let Some(notify) = &output.notify
    {
        for remote in &notify.remote {
            let port = remote.port.unwrap_or(53);
            let ip_addr = IpAddr::from_str(&remote.address)?;
            let addr = SocketAddr::new(ip_addr, port);
            let comms_policy = NameserverCommsSpec::Simple(SimpleNameserverCommsSpec {
                addr,
                tsig_key_name: None, // TODO
            });
            send_notify_to.push(comms_policy);
        }
    }

    let denial = match &kasp.denial.denial {
        DenialEnum::nsec(_) => SignerDenialSpec::NSec,
        DenialEnum::nsec3(nsec3) => SignerDenialSpec::NSec3 {
            opt_out: nsec3.opt_out.is_some(),
        },
    };

    let auto_ksk = ksk
        .map(|k| manual_or_automatic(k.manual_rollover))
        .unwrap_or_default();
    let auto_zsk = zsk
        .map(|k| manual_or_automatic(k.manual_rollover))
        .unwrap_or_default();
    let auto_csk = csk
        .map(|k| manual_or_automatic(k.manual_rollover))
        .unwrap_or_default();

    // We'll enable Cascades' automatic algorithm rollover support as
    // OpenDNSSEC 2.x apparently has support for algorithm rollover.
    // See: https://www.mail-archive.com/opendnssec-announce@lists.opendnssec.org/msg00012.html
    let auto_algorithm = RolloverSpec::default();

    // Cascade doesn't yet support restricting XFR from secondaries.
    // Allow XFR from any secondary.
    let provide_xfr_to = vec![];

    let record_signing_spec = RecordSigningSpec {
        signature_inception_offset: TimeSpan::from_secs(parse_ods_ts(
            &kasp.signatures.inception_offset,
        )),
        signature_lifetime: TimeSpan::from_secs(parse_ods_ts(
            kasp.signatures
                .validity
                .keyset
                .as_ref()
                .unwrap_or(&kasp.signatures.validity.default),
        )),
        signature_remain_time: TimeSpan::from_secs(parse_ods_ts(&kasp.signatures.refresh)),
    };

    let policy = cascade_policy::v1::Spec {
        loader: LoaderSpec {
            review: None, // ODS doesn't have this concept
        },
        key_manager: KeyManagerSpec {
            ksk: KskManagementSpec {
                validity: match ksk {
                    None => KeyValiditySpec::Forever,
                    Some(k) => {
                        KeyValiditySpec::Finite(TimeSpan::from_secs(parse_ods_ts(&k.lifetime)))
                    }
                },
                rollover: auto_ksk,
            },
            zsk: ZskManagementSpec {
                validity: match zsk {
                    None => KeyValiditySpec::Forever,
                    Some(k) => {
                        KeyValiditySpec::Finite(TimeSpan::from_secs(parse_ods_ts(&k.lifetime)))
                    }
                },
                rollover: auto_zsk,
            },
            csk: CskManagementSpec {
                validity: match csk {
                    None => KeyValiditySpec::Forever,
                    Some(k) => {
                        KeyValiditySpec::Finite(TimeSpan::from_secs(parse_ods_ts(&k.lifetime)))
                    }
                },
                rollover: auto_csk,
            },
            algorithm: auto_algorithm,
            ds_algorithm: DsAlgorithmSpec::default(),
            auto_remove: kasp.keys.purge.is_some(),
            auto_remove_delay: kasp
                .keys
                .purge
                .as_ref()
                .map(|ts| TimeSpan::from_secs(parse_ods_ts(ts)))
                .unwrap_or_else(|| TimeSpan::from_secs(0)),
            records: KeyManagerRecordsSpec {
                ttl: TimeSpan::from_secs(parse_ods_ts(&kasp.keys.ttl)),
                dnskey: record_signing_spec,
                cds: record_signing_spec,
            },
            generation: KeyManagerGenerationSpec {
                hsm_server_id,
                use_csk,
                algorithm: policy_algorithm.unwrap(),
            },
            publication_nameservers: Default::default(), // ODS doesn't have this concept
        },
        signer: SignerSpec {
            serial_policy: match kasp.zone.soa.serial.serial {
                SerialEnum::counter => SignerSerialPolicySpec::Counter,
                SerialEnum::datecounter => SignerSerialPolicySpec::DateCounter,
                SerialEnum::unixtime => SignerSerialPolicySpec::UnixTime,
                SerialEnum::keep => SignerSerialPolicySpec::Keep,
            },
            signature_inception_offset: TimeSpan::from_secs(parse_ods_ts(
                &kasp.signatures.inception_offset,
            )),
            signature_lifetime: TimeSpan::from_secs(parse_ods_ts(
                &kasp.signatures.validity.default,
            )),
            signature_remain_time: TimeSpan::from_secs(parse_ods_ts(&kasp.signatures.refresh)),
            denial,
            ..Default::default() // ODS doesn't have the other concepts in this struct
        },
        server: ServerSpec {
            outbound: OutboundSpec {
                provide_xfr_to,
                send_notify_to,
                ..Default::default()
            },
        },
    };

    Ok((
        VersionedSpec::V1(policy),
        key_length_upgraded,
        extra_keys_ignored,
    ))
}

fn manual_or_automatic(manual_rollover: Option<()>) -> RolloverSpec {
    if manual_rollover.is_some() {
        RolloverSpec {
            auto_start: false,
            auto_report: false,
            auto_expire: false,
            auto_done: false,
        }
    } else {
        RolloverSpec::default()
    }
}

// Parse a duration string of the form: P[n]Y[n]M[n]DT[n]H[n]M[n]S
// Based on duration_create_from_string() at:
// https://github.com/opendnssec/opendnssec/blob/b7b69f7090e0180354a342bc54449e065987f3f6/common/duration.c#L111
#[allow(non_snake_case)]
fn parse_ods_ts(timestamp: &str) -> u32 {
    if !timestamp.is_ascii() {
        panic!("Invalid OpenDNSSEC timestamp string '{timestamp}': not ASCII");
    }

    let mut X = timestamp.as_bytes();
    if X[0] != b'P' {
        panic!("Invalid OpenDNSSEC timestamp string '{timestamp}': missing leading 'P'");
    }

    let T_idx = X.iter().position(|c| *c == b'T');
    X = &X[1..]; // Move past P

    let years = parse_ods_ts_fragment(timestamp, 'Y', "years", &mut X, |_| true);
    let months = parse_ods_ts_fragment(timestamp, 'M', "months", &mut X, |idx| {
        T_idx.is_none() || idx < T_idx.unwrap()
    });
    let days = parse_ods_ts_fragment(timestamp, 'D', "days", &mut X, |_| true);

    if let Some(T_idx) = T_idx {
        X = &timestamp.as_bytes()[T_idx + 1..];
    }

    let hours = parse_ods_ts_fragment(timestamp, 'H', "hours", &mut X, |_| true);
    let minutes = parse_ods_ts_fragment(timestamp, 'M', "minutes", &mut X, |idx| {
        T_idx.is_some() && idx > T_idx.unwrap()
    });
    let seconds = parse_ods_ts_fragment(timestamp, 'S', "seconds", &mut X, |_| true);

    let weeks = parse_ods_ts_fragment(timestamp, 'S', "seconds", &mut X, |_| {
        years.is_none()
            && months.is_none()
            && days.is_none()
            && T_idx.is_none()
            && hours.is_none()
            && minutes.is_none()
            && seconds.is_none()
    });

    let mut ts: u32 = 0;
    if let Some(v) = years {
        ts += v * 365 * 24 * 60 * 60;
    }
    if let Some(v) = months {
        ts += v * 31 * 24 * 60 * 60;
    }
    if let Some(v) = weeks {
        ts += v * 7 * 24 * 60 * 60;
    }
    if let Some(v) = days {
        ts += v * 24 * 60 * 60;
    }
    if let Some(v) = hours {
        ts += v * 60 * 60;
    }
    if let Some(v) = minutes {
        ts += v * 60;
    }
    if let Some(v) = seconds {
        ts += v;
    }
    ts
}

fn parse_ods_ts_fragment<T: Fn(usize) -> bool>(
    timestamp: &str,
    unit: char,
    unit_name: &str,
    #[allow(non_snake_case)] X: &mut &[u8],
    filter: T,
) -> Option<u32> {
    if let Some(idx) = X.iter().position(|c| *c == unit as u8)
        && (filter)(idx)
    {
        let str = &X[..idx];
        let (rest, Some(v)) = atoi_with_rest(str) else {
            panic!(
                "Invalid OpenDNSSEC timestamp string '{timestamp}': invalid {unit_name} {}",
                String::from_utf8(str.to_vec()).unwrap()
            );
        };
        *X = rest;
        return Some(v);
    }
    None
}

// From: https://pages.pvv.ntnu.no/Projects/mysqladm-rs/main/docs/atoi/index.html
fn atoi_with_rest<I: atoi::FromRadix10>(text: &[u8]) -> (&[u8], Option<I>) {
    match I::from_radix_10(text) {
        (_, 0) => (text, None),
        (n, used) => (&text[used..], Some(n)),
    }
}

fn alg_to_key_parameters(key: Key) -> cascade_policy::v1::KeyGenerationParametersSpec {
    let algorithm = match key {
        Key::Ksk(k) => &k.algorithm,
        Key::Zsk(k) => &k.algorithm,
        Key::Csk(k) => &k.algorithm,
    };
    match algorithm.value.as_str() {
        "8" => cascade_policy::v1::KeyGenerationParametersSpec::RsaSha256(
            algorithm.length.parse().unwrap(),
        ),
        "10" => cascade_policy::v1::KeyGenerationParametersSpec::RsaSha512(
            algorithm.length.parse().unwrap(),
        ),
        "13" => cascade_policy::v1::KeyGenerationParametersSpec::EcdsaP256Sha256,
        "14" => cascade_policy::v1::KeyGenerationParametersSpec::EcdsaP384Sha384,
        "15" => cascade_policy::v1::KeyGenerationParametersSpec::Ed25519,
        "16" => cascade_policy::v1::KeyGenerationParametersSpec::Ed448,
        alg => panic!("Unsupported algorithm number {alg}"),
    }
}

enum Key<'a> {
    Ksk(&'a Ksk),
    Zsk(&'a Zsk),
    Csk(&'a Csk),
}

/// A wrapper around the sqlx MySQL and SQLite database drivers.
///
/// This wrapper exists because the sqlx `connect()` fn returns different
/// concrete types for different database drivers so making a database query
/// requires type specific code.
///
/// The sqlx crate also offers `AnyConnection` to abstract over the database
/// in use but that doesn't support u64 and u32 field types which we use in
/// many places to model the OpenDNSSEC database fields so we can't use that
/// either.
///
/// Perhaps a Box<dyn Connection> approach might be possible, but it was
/// quicker and simnpler to use an enum based wrapper approach plus we don't
/// need to support arbitrary database drivers so dyn is overkill, an enum
/// over the concrete drivers that we know we need to support is enough.
enum DbConn {
    #[cfg(not(test))]
    MySQL(sqlx::MySqlConnection),
    #[cfg(not(test))]
    SQLite(sqlx::SqliteConnection),
    #[cfg(test)]
    Test(TestDbSnapshot),
}

#[cfg(test)]
#[allow(non_snake_case)]
#[derive(Deserialize)]
struct TestDbSnapshot {
    pub databaseVersion: schema::db::DatabaseVersion,
    pub zone: Vec<schema::db::zone::Zone>,
}

impl DbConn {
    #[cfg(not(test))]
    async fn new<IO: FsOps>(datastore: &DatastoreEnum, _io: &IO) -> Result<DbConn, sqlx::Error> {
        match datastore {
            DatastoreEnum::mysql(Mysql {
                host,
                database,
                username,
                password,
            }) => {
                let (host, port) = match host {
                    Some(Host { address, port }) => (address.as_str(), *port),
                    None => ("127.0.0.1", 3306),
                };
                let url = format!("mysql://{username}:{password}@{host}:{port}/{database}");
                println!("Connecting to MySQL Enforcer database at {url}...");
                MySqlConnection::connect(&url).await.map(DbConn::MySQL)
            }
            DatastoreEnum::sqlite(db) => {
                let url = format!("sqlite://{}", db.0);
                println!("Connecting to SQLite Enforcer database at {url}...");
                SqliteConnection::connect(&url).await.map(DbConn::SQLite)
            }
            DatastoreEnum::test(_) => panic!("The test datastore is only for use by tests"),
        }
    }

    #[cfg(test)]
    async fn new<IO: FsOps>(datastore: &DatastoreEnum, io: &IO) -> Result<DbConn, sqlx::Error> {
        match datastore {
            DatastoreEnum::mysql(_) => panic!(
                "Tests don't currently support the <MySQL> datastore type, use <Test>db.ron</Test> instead"
            ),
            DatastoreEnum::sqlite(_) => panic!(
                "Tests don't currently support the <SQLite> datastore type, use <Test>db.ron</Test> instead"
            ),
            DatastoreEnum::test(ron_data_path) => {
                let ron_data = io.read_to_string(ron_data_path)?;
                let snapshot: TestDbSnapshot = ron::from_str(&ron_data).map_err(|err| {
                    sqlx::Error::Io(std::io::Error::other(format!(
                        "Failed to parse test db snapshot: {err}"
                    )))
                })?;
                Ok(Self::Test(snapshot))
            }
        }
    }

    async fn db_version(&mut self) -> Result<schema::db::DatabaseVersion, sqlx::Error> {
        // TODO: If we end up writing a lot of queries it might be good to
        // extract the common code into a helper function or even a proc
        // macro.
        #[cfg(not(test))]
        const Q: &str = "SELECT * FROM databaseVersion";
        match self {
            #[cfg(not(test))]
            DbConn::MySQL(c) => sqlx::query_as(Q).fetch_one(c).await,
            #[cfg(not(test))]
            DbConn::SQLite(c) => sqlx::query_as(Q).fetch_one(c).await,
            #[cfg(test)]
            DbConn::Test(db) => Ok(db.databaseVersion.clone()),
        }
    }

    async fn zones(&mut self) -> Result<Vec<schema::db::zone::Zone>, sqlx::Error> {
        #[cfg(not(test))]
        const Q: &str = "SELECT * FROM zone";
        match self {
            #[cfg(not(test))]
            DbConn::MySQL(c) => sqlx::query_as(Q).fetch_all(c).await,
            #[cfg(not(test))]
            DbConn::SQLite(c) => sqlx::query_as(Q).fetch_all(c).await,
            #[cfg(test)]
            DbConn::Test(db) => Ok(db.zone.clone()),
        }
    }
}

struct KeyToImport {
    pub locator: String,
    pub flags: u16,
    pub algorithm: u8,
    pub key_type: KeyType,
}

enum KeyType {
    Zsk,
    Ksk,
    Csk,
}

// TESTING
// let zones = sqlx::query_as::<_, schema::db::zone::Zone>("SELECT * FROM zone")
//     .fetch_all(&mut conn)
//     .await?;
// dbg!(zones);

// let policies = sqlx::query_as::<_, schema::db::policy::Policy>("SELECT * FROM policy")
//     .fetch_all(&mut conn)
//     .await?;
// dbg!(policies);

// let policy_keys = sqlx::query_as::<_, schema::db::policy::Key>("SELECT * FROM policyKey")
//     .fetch_all(&mut conn)
//     .await?;
// dbg!(policy_keys);

#[cfg(test)]
mod test {
    use std::{
        collections::HashSet,
        fmt::{Debug, Display},
        path::{Path, PathBuf},
        str::FromStr,
    };

    use pretty_assertions::assert_eq;

    use crate::{
        ForceMode, MigrateError, Migrator,
        io::{Fs, FsOps},
    };

    //--- Tests --------------------------------------------------------------

    #[tokio::test]
    async fn output_dir_already_exists() {
        let io = Fs::new();
        io.register_dir("out");

        let res =
            Migrator::migrate("conf.toml", "conf.xml", "out", ForceMode::default(), &io).await;
        let v = to_inner_err::<_, std::io::Error>(res);
        assert_eq!(v.kind(), std::io::ErrorKind::AlreadyExists);
    }

    #[tokio::test]
    async fn at_least_one_policy_required() -> anyhow::Result<()> {
        let res = run_test("minimal").await;
        let v = to_inner_err::<_, MigrateError>(res);
        assert_eq!(v, MigrateError::KaspPolicySetIsEmpty);
        Ok(())
    }

    #[tokio::test]
    async fn passthrough_not_supported_by_cascade_yet() -> anyhow::Result<()> {
        let res = run_test("1p-1z-with-passthrough").await;
        let v = to_inner_err::<_, MigrateError>(res);
        assert_eq!(
            v,
            MigrateError::NotYetSupportedByCascade(vec![
                "<Passthrough/> in ODS KASP policy 'minimal'".into()
            ])
        );
        Ok(())
    }

    #[tokio::test]
    async fn single_policy_no_zone() -> anyhow::Result<()> {
        let res = run_test("1p-0z").await;
        let v = to_inner_err::<_, MigrateError>(res);
        assert_eq!(v, MigrateError::OnlyUnusedKaspPoliciesFound);
        Ok(())
    }

    #[tokio::test]
    async fn single_policy_no_zone_missing_hsm_pin() -> anyhow::Result<()> {
        let res = run_test("1p-0z-missing-hsm-pin").await;
        let v = to_inner_err::<_, MigrateError>(res);
        assert_eq!(
            v,
            MigrateError::NotYetSupportedByCascade(vec![
                "Missing <PIN/> in ODS HSM repository 'somehsm'".into()
            ])
        );
        Ok(())
    }

    #[tokio::test]
    async fn single_policy_one_zone() -> anyhow::Result<()> {
        run_test("1p-1z").await?;
        Ok(())
    }

    // OpenDNSSEC 1.4 XML files are compatible with those of 2.x and so we
    // cannot detect that we are running under an older version of OpenDNSSEC
    // by parsing those files. We also cannot easily invoke an ODS CLI command
    // to get the ODS version as that implies knowing which command to issue,
    // may depend on permissions, and doesn't say that the ODS binary we query
    // is the one being used by the user. We can however check the database as
    // ODS 2.x introduced the databaseVersion table, if we don't find that we
    // should abort.
    #[tokio::test]
    async fn single_policy_one_zone_ods_1_4_14() -> anyhow::Result<()> {
        let res = run_test("1p-1z-ods-1.4.14").await;
        let v = to_inner_err::<_, sqlx::Error>(res);
        let sqlx::Error::Io(io_err) = v else {
            panic!("Expected an IO error");
        };
        assert_eq!(io_err.kind(), std::io::ErrorKind::Other);
        assert!(
            io_err
                .to_string()
                .contains("missing field named `databaseVersion`")
        );
        Ok(())
    }

    #[tokio::test]
    async fn cascade_hsm_bridge_should_use_same_user_and_group_as_ods_signer() -> anyhow::Result<()>
    {
        run_test("1p-1z-signer-privs-user-and-group").await?;
        Ok(())
    }

    #[tokio::test]
    async fn single_policy_two_zones_two_hsms() -> anyhow::Result<()> {
        run_test("1p-2z-2hsm").await?;
        Ok(())
    }

    #[tokio::test]
    async fn cascade_hsm_bridge_should_use_same_user_as_ods_signer() -> anyhow::Result<()> {
        run_test("1p-1z-signer-privs-user-only").await?;
        Ok(())
    }

    #[tokio::test]
    async fn require_consistent_zones_xml() -> anyhow::Result<()> {
        let res = run_test("1p-1z-inconsistent-zones-xml").await;
        let v = to_inner_err::<_, MigrateError>(res);
        dbg!(&v);
        assert!(matches!(v, MigrateError::InconsistentState(_)));
        Ok(())
    }

    #[tokio::test]
    async fn require_signconf_written_true() -> anyhow::Result<()> {
        let res = run_test("1p-1z-signconf-write-pending").await;
        let v = to_inner_err::<_, MigrateError>(res);
        assert!(matches!(v, MigrateError::OutdatedState(_)));
        Ok(())
    }

    #[tokio::test]
    async fn force_nsec3_to_bcp_settings() -> anyhow::Result<()> {
        run_test("1p-1z-non-bcp-nsec3").await?;
        Ok(())
    }

    #[tokio::test]
    #[should_panic(
        expected = "Mixed key algorithms in ODS KASP policy 'minimal': 8 (len 1048) != 8 (len 2047)"
    )]
    async fn mismatched_ksk_lengths1() {
        run_test("1p-1z-use-longest-ksk").await.unwrap();
    }

    #[tokio::test]
    #[should_panic(
        expected = "Mixed key algorithms in ODS KASP policy 'minimal': 8 (len 2047) != 8 (len 1048)"
    )]
    async fn mismatched_ksk_lengths2() {
        run_test("1p-1z-use-longest-ksk2").await.unwrap();
    }

    #[tokio::test]
    async fn force_use_longest_ksk() -> anyhow::Result<()> {
        force_run_test("1p-1z-use-longest-ksk").await?;
        force_run_test("1p-1z-use-longest-ksk2").await?;
        Ok(())
    }

    #[tokio::test]
    #[should_panic(
        expected = "Mixed key algorithms in ODS KASP policy 'minimal': 8 (len 2047) != 8 (len 1048)"
    )]
    async fn mismatched_zsk_lengths1() {
        run_test("1p-1z-use-longest-zsk").await.unwrap();
    }

    #[tokio::test]
    #[should_panic(
        expected = "Mixed key algorithms in ODS KASP policy 'minimal': 8 (len 2047) != 8 (len 1048)"
    )]
    async fn mismatched_zsk_lengths2() {
        run_test("1p-1z-use-longest-zsk2").await.unwrap();
    }

    #[tokio::test]
    async fn force_use_longest_zsk() -> anyhow::Result<()> {
        force_run_test("1p-1z-use-longest-zsk").await?;
        force_run_test("1p-1z-use-longest-zsk2").await?;
        Ok(())
    }

    #[tokio::test]
    #[should_panic(
        expected = "Mixed key algorithms in ODS KASP policy 'minimal': 8 (len 2048) != 10 (len 2048)"
    )]
    async fn too_many_ksks() {
        run_test("1p-1z-ignore-extra-ksks").await.unwrap();
    }

    #[tokio::test]
    async fn force_use_first_ksk() -> anyhow::Result<()> {
        force_run_test("1p-1z-ignore-extra-ksks").await?;
        Ok(())
    }

    #[tokio::test]
    #[should_panic(
        expected = "Mixed key algorithms in ODS KASP policy 'minimal': 8 (len 2048) != 10 (len 2048)"
    )]
    async fn too_many_zsks() {
        run_test("1p-1z-ignore-extra-zsks").await.unwrap();
    }

    #[tokio::test]
    async fn force_use_first_zsk() -> anyhow::Result<()> {
        force_run_test("1p-1z-ignore-extra-zsks").await?;
        Ok(())
    }

    #[tokio::test]
    #[should_panic(
        expected = "Mixed key algorithms in ODS KASP policy 'minimal': 8 (len 2048) != 10 (len 2048)"
    )]
    async fn too_many_csks() {
        run_test("1p-1z-ignore-extra-csks").await.unwrap();
    }

    #[tokio::test]
    async fn force_use_first_csk() -> anyhow::Result<()> {
        force_run_test("1p-1z-ignore-extra-csks").await?;
        Ok(())
    }

    #[tokio::test]
    async fn warn_about_jitter() -> anyhow::Result<()> {
        run_test("1p-1z-with-jitter").await?;
        Ok(())
    }

    //--- Helper functions ---------------------------------------------------

    async fn run_test(test_name: &'static str) -> anyhow::Result<Fs> {
        do_run_test(test_name, false).await
    }

    async fn force_run_test(test_name: &'static str) -> anyhow::Result<Fs> {
        do_run_test(test_name, true).await
    }

    async fn do_run_test(test_name: &'static str, force: bool) -> anyhow::Result<Fs> {
        let test_dir = PathBuf::from_str(&format!("./test-data/{test_name}/")).unwrap();

        // Create a simulated file system to read input files from and write
        // generated outputs to.
        let io = Fs::new();

        // Remember the input paths used.
        let mut input_paths = HashSet::new();

        // Add test inputs to the simulated filesystem.
        for entry in std::fs::read_dir(&test_dir)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_dir()
                && let Some(fname) = path.file_name()
            {
                let fname = Path::new(fname);
                let content = std::fs::read_to_string(&path)?;
                input_paths.insert(fname.to_path_buf());
                io.register_file(fname, content);
            }
        }

        // Run the migration.
        let force = match force {
            false => ForceMode::Disabled,
            true => ForceMode::Testing,
        };
        Migrator::migrate("conf.toml", "conf.xml", "out", force, &io).await?;

        // Verify the expected outputs
        let mut expected_paths = HashSet::new();
        let expected_dir = test_dir.join("expected");
        get_paths_in_dir(&expected_dir, &mut expected_paths)?;

        // Normalize the paths.
        let mut expected_paths = expected_paths
            .iter()
            .map(|p| {
                p.strip_prefix(&expected_dir).unwrap_or_else(|_| {
                    panic!("No {} in '{}?", expected_dir.display(), p.display())
                })
            })
            .collect::<Vec<_>>();
        expected_paths.sort();

        let actual_paths = io.file_paths();
        let mut actual_paths = actual_paths
            .iter()
            // Filter out the input paths, we're only interested in generated
            // outputs
            .filter(|p| !input_paths.contains(*p))
            // Filter out generated debug files.
            .filter(|p| !p.starts_with("debug/"))
            .map(|p| {
                p.strip_prefix("out/")
                    .unwrap_or_else(|_| panic!("No 'out/' in '{}'?", p.display()))
            })
            .collect::<Vec<_>>();
        actual_paths.sort();

        // Compare the set of expected vs actual output paths.
        assert_eq!(
            expected_paths,
            actual_paths,
            "The files in '{}' do not match the generated output files",
            expected_dir.display()
        );

        // Compare the contents of the expected vs actual output files.
        for path in actual_paths {
            // Load the expected file content.
            let expected = std::fs::read_to_string(expected_dir.join(path))?;
            // Load the actual generated file content.
            let actual = io.read_to_string(format!("out/{}", path.display()))?;
            // Compare the two.
            assert_eq!(
                expected,
                actual,
                "Expected test output '{}' does not match the actual output '{}'",
                expected_dir.join(path).display(),
                path.display(),
            );
        }

        Ok(io)
    }

    fn get_paths_in_dir<P: AsRef<Path>>(
        path: P,
        out_paths: &mut HashSet<PathBuf>,
    ) -> std::io::Result<()> {
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                get_paths_in_dir(path, out_paths)?;
            } else {
                out_paths.insert(path.to_path_buf());
            }
        }
        Ok(())
    }

    fn to_inner_err<T, E>(res: Result<T, anyhow::Error>) -> E
    where
        E: Display + Debug + Send + Sync + 'static,
    {
        assert!(res.is_err());
        let err = res.err().unwrap();
        match err.downcast::<E>() {
            Err(err) => {
                panic!(
                    "Expected inner error of type {} but got {err:#?}",
                    std::any::type_name::<E>()
                );
            }
            Ok(v) => v,
        }
    }
}
