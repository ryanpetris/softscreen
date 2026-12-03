use std::error::Error;
use std::fs::{self, File};
use std::io::{self, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, GeneralSubtree, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, NameConstraints, PublicKeyData, SanType,
};
use ring::digest::{SHA256, digest};
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use tempfile::NamedTempFile;
use time::{Duration, OffsetDateTime};
use x509_parser::{oid_registry::OID_X509_EXT_NAME_CONSTRAINTS, parse_x509_certificate};

type IdentityError = Box<dyn Error + Send + Sync>;

const LEAF_LIFETIME: Duration = Duration::days(90);
const ISSUER_FILE: &str = "softscreen-issuer.pem";

pub(crate) struct Identity {
    pub config: Arc<ServerConfig>,
    pub fingerprint: String,
    pub issuer_cert: CertificateDer<'static>,
    pub refresh_at: SystemTime,
}

/// Loads the receiver's own signing authority from its local application data directory.
pub(crate) fn load(dir: &Path, address: IpAddr) -> Result<Identity, IdentityError> {
    load_at(dir, address, OffsetDateTime::now_utc())
}

fn load_at(dir: &Path, address: IpAddr, now: OffsetDateTime) -> Result<Identity, IdentityError> {
    let private = dir.join("private");
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    for path in [dir, private.as_path()] {
        builder.create(path)?;
        let meta = path.symlink_metadata()?;
        if !meta.is_dir() {
            return Err("TLS identity storage requires a local application directory".into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mask = if path == private { 0o077 } else { 0o022 };
            if meta.permissions().mode() & mask != 0 {
                return Err(
                    "TLS identity directory permissions allow access by other users".into(),
                );
            }
        }
    }

    // Two receiver processes starting together must publish the same trust anchor.
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(private.join("issuer.lock"))?;
    lock.lock()?;
    let bundle_path = private.join("issuer.pem");
    let issuer_path = dir.join(ISSUER_FILE);
    let ca = match bundle_path.symlink_metadata() {
        Ok(meta) => {
            if !meta.is_file() {
                return Err("TLS issuer bundle must be a regular file".into());
            }
            #[cfg(unix)]
            if std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o077 != 0 {
                return Err("TLS issuer key is accessible by other users".into());
            }
            Authority::parse(&fs::read(&bundle_path)?, now)?
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if issuer_path.try_exists()? {
                return Err("Public issuer exists but its private signing key is missing".into());
            }
            None
        }
        Err(e) => return Err(e.into()),
    };
    let ca = match ca {
        Some(ca) => ca,
        None => Authority::create(&bundle_path, now)?,
    };

    let pem = pem::encode(&pem::Pem::new("CERTIFICATE", ca.der.as_ref()));
    if fs::read(&issuer_path).as_deref().ok() != Some(pem.as_bytes()) {
        atomic_write(&issuer_path, pem.as_bytes())?;
    }

    let mut params = CertificateParams::default();
    params
        .distinguished_name
        .push(DnType::CommonName, "Softscreen");
    params.subject_alt_names.push(SanType::IpAddress(address));
    params.key_usages.push(KeyUsagePurpose::DigitalSignature);
    params
        .extended_key_usages
        .push(ExtendedKeyUsagePurpose::ServerAuth);
    params.use_authority_key_identifier_extension = true;
    params.not_before = now - Duration::minutes(5);
    params.not_after = now + LEAF_LIFETIME;

    let key = KeyPair::generate()?;
    let issuer = Issuer::from_ca_cert_der(&ca.der, ca.key)?;
    let leaf = params.signed_by(&key, &issuer)?;
    let mut config =
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone(), ca.der.clone()],
                PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
            )?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];

    Ok(Identity {
        config: Arc::new(config),
        fingerprint: fingerprint(&ca.der),
        issuer_cert: ca.der,
        refresh_at: (params.not_after - Duration::days(7)).into(),
    })
}

/// Parses the stable issuer key. Native clients still validate the leaf with WebPKI.
pub(crate) fn issuer_key(der: &[u8], now: SystemTime) -> Result<Vec<u8>, IdentityError> {
    let (rest, cert) = parse_x509_certificate(der)?;
    if !rest.is_empty()
        || cert.subject() != cert.issuer()
        || !cert
            .validity()
            .is_valid_at(x509_parser::time::ASN1Time::new(now.into()))
        || !cert.is_ca()
        || !cert
            .key_usage()?
            .is_some_and(|usage| usage.value.key_cert_sign())
        || !cert
            .extended_key_usage()?
            .is_some_and(|usage| usage.value.server_auth)
    {
        return Err("Invalid receiver issuer certificate.".into());
    }
    cert.verify_signature(None)?;
    Ok(cert.public_key().raw.to_vec())
}

struct Authority {
    der: CertificateDer<'static>,
    key: KeyPair,
}

impl Authority {
    fn create(path: &Path, now: OffsetDateTime) -> Result<Self, IdentityError> {
        let mut params = CertificateParams::default();
        params
            .distinguished_name
            .push(DnType::CommonName, "Softscreen receiver CA");
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        params.name_constraints = Some(NameConstraints {
            permitted_subtrees: Vec::new(),
            excluded_subtrees: vec![GeneralSubtree::DnsName(String::new())],
        });
        params.key_usages.push(KeyUsagePurpose::KeyCertSign);
        params
            .extended_key_usages
            .push(ExtendedKeyUsagePurpose::ServerAuth);
        params.not_before = now - Duration::minutes(5);
        params.not_after = now + Duration::days(3650);
        let key = KeyPair::generate()?;
        let cert = params.self_signed(&key)?;
        let bundle = cert.pem() + &key.serialize_pem();
        atomic_write(path, bundle.as_bytes())?;
        Ok(Self {
            der: cert.der().clone(),
            key,
        })
    }

    fn parse(bundle: &[u8], now: OffsetDateTime) -> Result<Option<Self>, IdentityError> {
        let blocks = pem::parse_many(bundle)?;
        let [cert, key] = blocks.as_slice() else {
            return Err("Incomplete TLS issuer bundle".into());
        };
        if cert.tag() != "CERTIFICATE" || key.tag() != "PRIVATE KEY" {
            return Err("Invalid TLS issuer bundle".into());
        }
        let key = KeyPair::try_from(key.contents())?;
        let (trailing, x509) = parse_x509_certificate(cert.contents())?;
        if !trailing.is_empty()
            || x509.subject() != x509.issuer()
            || x509.public_key().raw != key.subject_public_key_info()
            || !x509
                .basic_constraints()?
                .is_some_and(|bc| bc.value.ca && bc.value.path_len_constraint == Some(0))
            || !x509
                .key_usage()?
                .is_some_and(|usage| usage.value.key_cert_sign())
            || !x509
                .extended_key_usage()?
                .is_some_and(|usage| usage.value.server_auth)
        {
            return Err("Invalid TLS issuer certificate or signing key".into());
        }
        x509.verify_signature(None)?;
        let validity = x509.validity();
        if validity.not_before.to_datetime() > now {
            return Err("TLS issuer is not yet valid. Check the receiver clock.".into());
        }
        let Some(constraints) = x509.get_extension_unique(&OID_X509_EXT_NAME_CONSTRAINTS)? else {
            return Ok(None);
        };
        // DER sequence containing only excludedSubtrees [1], with one empty dNSName [2].
        const EXCLUDE_ALL_DNS: &[u8] = &[0x30, 6, 0xa1, 4, 0x30, 2, 0x82, 0];
        if !constraints.critical || constraints.value != EXCLUDE_ALL_DNS {
            return Err("Unexpected TLS issuer name constraints".into());
        }
        if validity.not_after.to_datetime() <= now + LEAF_LIFETIME {
            return Ok(None);
        }
        Ok(Some(Self {
            der: cert.contents().to_vec().into(),
            key,
        }))
    }
}

fn fingerprint(der: &[u8]) -> String {
    data_encoding::HEXLOWER.encode(digest(&SHA256, der).as_ref())
}

fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("Missing parent directory"))?;
    let mut temp = NamedTempFile::new_in(dir)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    Ok(())
}

/// Exports the certificate identified on the receiver screen. Android returns
/// after queuing the picker. Desktop returns the saved file's path.
pub(crate) fn export_issuer(
    cert: &CertificateDer<'_>,
    expected_fingerprint: &str,
) -> Result<Option<PathBuf>, IdentityError> {
    let pem = public_pem(cert, expected_fingerprint)?;
    #[cfg(target_os = "android")]
    {
        crate::platform::export_issuer_pem(pem.as_bytes())?;
        Ok(None)
    }
    #[cfg(not(target_os = "android"))]
    {
        let downloads = dirs::download_dir()
            .or_else(|| dirs::home_dir().map(|dir| dir.join("Downloads")))
            .ok_or("Cannot locate the Downloads folder")?;
        Ok(Some(save_public_pem(
            &downloads,
            expected_fingerprint,
            &pem,
        )?))
    }
}

fn public_pem(
    cert: &CertificateDer<'_>,
    expected_fingerprint: &str,
) -> Result<String, IdentityError> {
    if fingerprint(cert) != expected_fingerprint {
        return Err("Issuer fingerprint changed. Check the receiver screen.".into());
    }
    Ok(pem::encode(&pem::Pem::new("CERTIFICATE", cert.as_ref())))
}

#[cfg(not(target_os = "android"))]
fn save_public_pem(dir: &Path, fingerprint: &str, pem: &str) -> io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let path = dir.join(format!("Softscreen-issuer-{}.pem", &fingerprint[..12]));
    let mut temp = NamedTempFile::new_in(dir)?;
    temp.write_all(pem.as_bytes())?;
    temp.as_file().sync_all()?;
    match temp.persist_noclobber(&path) {
        Ok(_) => Ok(path),
        Err(e)
            if e.error.kind() == io::ErrorKind::AlreadyExists
                && fs::read(&path)? == pem.as_bytes() =>
        {
            Ok(path)
        }
        Err(e) => Err(e.error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::{ServerName, pem::PemObject};
    use rustls::{ClientConfig, ClientConnection, Connection, RootCertStore, ServerConnection};
    use std::io::Cursor;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use x509_parser::extensions::GeneralName;

    const V4: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
    const V6: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1);

    fn handshake(
        id: &Identity,
        roots: &Identity,
        address: IpAddr,
    ) -> Result<CertificateDer<'static>, IdentityError> {
        let mut trusted = RootCertStore::empty();
        trusted.add(roots.issuer_cert.clone())?;
        let config =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()?
                .with_root_certificates(trusted)
                .with_no_client_auth();
        let mut client = Connection::Client(ClientConnection::new(
            Arc::new(config),
            ServerName::from(address),
        )?);
        let mut server = Connection::Server(ServerConnection::new(id.config.clone())?);
        while client.is_handshaking() || server.is_handshaking() {
            fn transfer(from: &mut Connection, to: &mut Connection) -> Result<(), IdentityError> {
                let mut buf = Vec::new();
                from.write_tls(&mut buf)?;
                let mut input = Cursor::new(&buf);
                while input.position() < buf.len() as u64 {
                    to.read_tls(&mut input)?;
                    to.process_new_packets()?;
                }
                Ok(())
            }
            transfer(&mut client, &mut server)?;
            transfer(&mut server, &mut client)?;
        }
        Ok(client.peer_certificates().unwrap()[0].clone())
    }

    #[test]
    fn clients_validate_the_address_and_the_installation() {
        let dir = tempfile::tempdir().unwrap();
        let first = load(dir.path(), V4).unwrap();
        let (_, issuer) = parse_x509_certificate(&first.issuer_cert).unwrap();
        let constraints = issuer.name_constraints().unwrap().unwrap();
        assert!(constraints.critical);
        assert!(constraints.value.permitted_subtrees.is_none());
        let excluded = constraints.value.excluded_subtrees.as_deref().unwrap();
        assert_eq!(excluded.len(), 1);
        assert_eq!(excluded[0].base, GeneralName::DNSName(""));
        let leaf = handshake(&first, &first, V4).unwrap();
        let second = load(dir.path(), V6.into()).unwrap();
        assert_eq!(first.fingerprint, second.fingerprint);
        let new_leaf = handshake(&second, &first, V6.into()).unwrap();
        assert_ne!(leaf, new_leaf);
        let (_, parsed) = parse_x509_certificate(&new_leaf).unwrap();
        assert_eq!(
            parsed
                .subject_alternative_name()
                .unwrap()
                .unwrap()
                .value
                .general_names,
            [GeneralName::IPAddress(&V6.octets())]
        );
        assert!(
            parsed
                .extended_key_usage()
                .unwrap()
                .unwrap()
                .value
                .server_auth
        );
        assert!(!parsed.is_ca());
        assert!(handshake(&second, &first, V4).is_err());

        let other_dir = tempfile::tempdir().unwrap();
        let other = load(other_dir.path(), V6.into()).unwrap();
        assert_ne!(second.fingerprint, other.fingerprint);
        assert!(handshake(&second, &other, V6.into()).is_err());
    }

    #[test]
    fn reprovisions_an_unconstrained_issuer_once() {
        let dir = tempfile::tempdir().unwrap();
        let private = dir.path().join("private");
        fs::create_dir(&private).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let mut params = CertificateParams::default();
        params
            .distinguished_name
            .push(DnType::CommonName, "Softscreen receiver CA");
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        params.key_usages.push(KeyUsagePurpose::KeyCertSign);
        params
            .extended_key_usages
            .push(ExtendedKeyUsagePurpose::ServerAuth);
        let previous_key = KeyPair::generate().unwrap();
        let previous = params.self_signed(&previous_key).unwrap();
        let bundle = previous.pem() + &previous_key.serialize_pem();
        atomic_write(&private.join("issuer.pem"), bundle.as_bytes()).unwrap();
        let public = dir.path().join(ISSUER_FILE);
        atomic_write(&public, previous.pem().as_bytes()).unwrap();

        let current = load(dir.path(), V4).unwrap();
        assert_ne!(current.fingerprint, fingerprint(previous.der()));
        let (_, issuer) = parse_x509_certificate(&current.issuer_cert).unwrap();
        assert_ne!(
            issuer.public_key().raw,
            previous_key.subject_public_key_info()
        );
        assert_eq!(
            CertificateDer::from_pem_file(public).unwrap(),
            current.issuer_cert
        );
        assert_eq!(
            load(dir.path(), V4).unwrap().fingerprint,
            current.fingerprint
        );
    }

    #[test]
    fn renews_before_expiry_and_reprovisions_an_expiring_issuer() {
        let dir = tempfile::tempdir().unwrap();
        let now = OffsetDateTime::now_utc();
        let first = load_at(dir.path(), V4, now).unwrap();
        let leaf = handshake(&first, &first, V4).unwrap();
        let (_, cert) = parse_x509_certificate(&leaf).unwrap();
        let renewal: OffsetDateTime = first.refresh_at.into();
        assert!(renewal > now && renewal < cert.validity().not_after.to_datetime());
        let next = load_at(dir.path(), V4, renewal).unwrap();
        assert_eq!(first.fingerprint, next.fingerprint);
        assert!(next.refresh_at > first.refresh_at);
        let exported_before_rotation = fs::read_to_string(dir.path().join(ISSUER_FILE)).unwrap();
        let rotated = load_at(dir.path(), V4, now + Duration::days(3650)).unwrap();
        assert_ne!(rotated.fingerprint, first.fingerprint);
        let exported = public_pem(&first.issuer_cert, &first.fingerprint).unwrap();
        assert_eq!(exported, exported_before_rotation);
        assert!(handshake(&first, &first, V4).is_ok());
        assert_eq!(
            rotated.fingerprint,
            fingerprint(&CertificateDer::from_pem_file(dir.path().join(ISSUER_FILE)).unwrap())
        );
    }

    #[test]
    fn invalid_private_state_is_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("private/issuer.pem");
        let original = load(dir.path(), V4).unwrap();
        let private = fs::read(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(load(dir.path(), V4).is_err());
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let mismatched = fs::read_to_string(dir.path().join(ISSUER_FILE)).unwrap()
            + &KeyPair::generate().unwrap().serialize_pem();
        fs::write(&path, &mismatched).unwrap();
        assert!(load(dir.path(), V4).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), mismatched);
        fs::remove_file(&path).unwrap();
        assert!(load(dir.path(), V4).is_err());
        atomic_write(&path, &private).unwrap();
        assert_eq!(
            load(dir.path(), V4).unwrap().fingerprint,
            original.fingerprint
        );
    }

    #[test]
    fn concurrent_starts_use_one_issuer() {
        let dir = tempfile::tempdir().unwrap();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            let start = || {
                barrier.wait();
                load(dir.path(), V4).unwrap().fingerprint
            };
            let a = s.spawn(start);
            assert_eq!(start(), a.join().unwrap());
        });
    }

    #[test]
    fn export_writes_only_the_displayed_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let id = load(dir.path(), V4).unwrap();
        let expected = fs::read_to_string(dir.path().join(ISSUER_FILE)).unwrap();
        let blocks = pem::parse_many(&expected).unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].tag(), "CERTIFICATE");
        assert_eq!(fingerprint(blocks[0].contents()), id.fingerprint);
        assert!(export_issuer(&id.issuer_cert, "incorrect fingerprint").is_err());
        let cert = CertificateDer::from_pem_file(dir.path().join("private/issuer.pem")).unwrap();
        let public = public_pem(&cert, &id.fingerprint).unwrap();
        assert_eq!(public, expected);
        #[cfg(not(target_os = "android"))]
        {
            let downloads = dir.path().join("Downloads");
            let saved = save_public_pem(&downloads, &id.fingerprint, &public).unwrap();
            assert_eq!(fs::read_to_string(&saved).unwrap(), expected);
            assert_eq!(
                save_public_pem(&downloads, &id.fingerprint, &public).unwrap(),
                saved
            );
            fs::write(&saved, "another document").unwrap();
            assert!(save_public_pem(&downloads, &id.fingerprint, &public).is_err());
            assert_eq!(fs::read_to_string(saved).unwrap(), "another document");
        }
    }
}
