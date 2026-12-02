//! `tsql-serve` — listen for TDS clients (sqlcmd, ODBC, JDBC, ADO.NET, tiberius, ...).
//!
//! ```text
//! tsql-serve [DATA_DIR] [--port N] [--bind ADDR] [--sa-password PW] [--pool-pages N]
//!             [--tls-cert FILE --tls-key FILE | --no-tls] [--force-encryption] [--tls13] [--no-mars]
//!             [--aad-tenant ID --aad-jwks FILE [--aad-audience URI]...]
//!             [--kerberos [--kerberos-service SPN] [--kerberos-keytab FILE] [--allow-ntlm]]
//! ```
use tsql_server::tds::{AadConfig, AuthConfig, JwksSource, KerberosConfig, Listener, ListenerTls};
use tsql_server::{Server, StorageOptions};

fn usage() -> ! {
    eprintln!(
        "usage: tsql-serve [DATA_DIR] [--port N] [--bind ADDR] [--sa-password PW] [--pool-pages N]\n\
                          [--tls-cert FILE --tls-key FILE | --no-tls] [--force-encryption] [--tls13] [--no-mars]\n\
                          [--aad-tenant ID --aad-jwks FILE [--aad-audience URI]...]\n\
                          [--kerberos [--kerberos-service SPN] [--kerberos-keytab FILE] [--allow-ntlm]]\n\n\
         DATA_DIR        directory for the durable database (omitted: in-memory only)\n\
         --port N        TCP port (default 1433)\n\
         --bind ADDR     address to listen on (default 127.0.0.1)\n\
         --sa-password   password for the sa login (or set TSQL_SA_PASSWORD); without one only logins you\n\
                         create beforehand can connect\n\
         --pool-pages N  buffer pool size in 8 KiB pages\n\
         --tls-cert/--tls-key  PEM certificate (chain) and private key for TLS; without them a self-signed\n\
                         certificate is generated at start-up, as SQL Server does (clients must then trust it)\n\
         --no-tls        do not offer TLS at all\n\
         --tls13         also offer TLS 1.3 (TLS 1.2 only by default)\n\
         --no-mars       do not grant MARS (multiple active result sets) to clients that ask for it\n\
         --force-encryption  refuse clients that cannot use TLS and encrypt every session\n\
         --aad-tenant ID --aad-jwks FILE  accept Azure AD access tokens of tenant ID, checked against the signing keys\n\
                         in FILE (a JWKS document); --aad-audience URI (repeatable) sets the accepted audience\n\
         --kerberos      accept Kerberos (integrated) logins; needs a build with kerberos-windows, kerberos-linux or\n\
                         kerberos-macos (see docs/authentication.md)\n\
         --kerberos-service SPN   the service principal (e.g. MSSQLSvc/host.example.com:1433)\n\
         --kerberos-keytab FILE   the keytab holding its key (Linux, macOS)\n\
         --allow-ntlm    Windows: also accept the NTLM fallback of Negotiate"
    );
    std::process::exit(2)
}

fn main() {
    tsql_server::limits::raise_open_files();
    let mut dir: Option<String> = None;
    let mut port: u16 = 1433;
    let mut bind = "127.0.0.1".to_string();
    let mut sa = std::env::var("TSQL_SA_PASSWORD").ok();
    let mut opts = StorageOptions::default();
    let mut tls = ListenerTls::default();
    let mut mars = true;
    let (mut aad_tenant, mut aad_jwks, mut aad_aud) = (None::<String>, None::<String>, Vec::<String>::new());
    let (mut kerberos, mut krb_service, mut krb_keytab, mut allow_ntlm) = (false, None::<String>, None::<String>, false);
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if tls.take(&a, &mut args) {
            continue;
        }
        match a.as_str() {
            "--port" => port = args.next().and_then(|v| v.parse().ok()).unwrap_or_else(|| usage()),
            "--bind" => bind = args.next().unwrap_or_else(|| usage()),
            "--sa-password" => sa = Some(args.next().unwrap_or_else(|| usage())),
            "--pool-pages" => opts.pool_pages = args.next().and_then(|v| v.parse().ok()).unwrap_or_else(|| usage()),
            "--no-mars" => mars = false,
            "--aad-tenant" => aad_tenant = Some(args.next().unwrap_or_else(|| usage())),
            "--aad-jwks" => aad_jwks = Some(args.next().unwrap_or_else(|| usage())),
            "--aad-audience" => aad_aud.push(args.next().unwrap_or_else(|| usage())),
            "--kerberos" => kerberos = true,
            "--kerberos-service" => krb_service = Some(args.next().unwrap_or_else(|| usage())),
            "--kerberos-keytab" => krb_keytab = Some(args.next().unwrap_or_else(|| usage())),
            "--allow-ntlm" => allow_ntlm = true,
            "-h" | "--help" => usage(),
            other if !other.starts_with('-') && dir.is_none() => dir = Some(other.to_string()),
            _ => usage(),
        }
    }
    let server = match &dir {
        Some(d) => match Server::open_with(d, opts) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("cannot open {}: {}", d, e);
                std::process::exit(1);
            }
        },
        None => Server::new(),
    };
    if let Some(pw) = sa {
        let mut c = server.connect();
        let r = c.execute(&format!("ALTER LOGIN sa WITH PASSWORD = N'{}'", pw.replace('\'', "''")));
        if let Some(e) = r.first_error() {
            eprintln!("cannot set the sa password: {}", e);
            std::process::exit(1);
        }
    }
    let (mut cfg, tls_note) = tls.config(&bind).unwrap_or_else(|e| {
        eprintln!("{}", e);
        std::process::exit(1);
    });
    cfg.mars = mars;
    let mut auth = AuthConfig::default();
    match (aad_tenant, aad_jwks) {
        (Some(tenant), Some(jwks)) => auth.aad = Some(AadConfig { tenant, audiences: aad_aud, jwks: JwksSource::File(jwks.into()) }),
        (None, None) => {}
        _ => {
            eprintln!("--aad-tenant and --aad-jwks go together");
            std::process::exit(2);
        }
    }
    if kerberos {
        if !tsql_server::tds::auth::kerberos_built_in() {
            eprintln!("--kerberos: this build has no Kerberos support; build with --features kerberos-windows, kerberos-linux or kerberos-macos (docs/authentication.md)");
            std::process::exit(2);
        }
        auth.kerberos = Some(KerberosConfig { service: krb_service, keytab: krb_keytab.map(Into::into), allow_ntlm });
    }
    cfg.auth = auth;
    let listener = match Listener::bind(server, (bind.as_str(), port), cfg) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cannot listen on {}:{}: {}", bind, port, e);
            std::process::exit(1);
        }
    };
    eprintln!("tsql-server listening on {} (TDS 7.4, {}); data: {}", listener.local_addr(), tls_note, dir.as_deref().unwrap_or("in memory"));
    listener.wait();
}

// The memory allocator of Windows is slow for the many small allocations of the engine; `--features fast-alloc` links mimalloc
// instead (about a third less time on the benchmark; see docs/performance.md). It is C code, so it is not on by default.
#[cfg(feature = "fast-alloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;
