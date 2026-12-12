//! Render the annotated configuration fields without modifying the checkout.
use palpo::config::*;

fn main() {
    for section in [
        ServerConfig::CONFIG_EXAMPLE,
        AdminConfig::CONFIG_EXAMPLE,
        BlurhashConfig::CONFIG_EXAMPLE,
        CompressionConfig::CONFIG_EXAMPLE,
        DelayedEventsConfig::CONFIG_EXAMPLE,
        DelegatedAuthConfig::CONFIG_EXAMPLE,
        FederationConfig::CONFIG_EXAMPLE,
        HttpClientConfig::CONFIG_EXAMPLE,
        JwtConfig::CONFIG_EXAMPLE,
        LoggerConfig::CONFIG_EXAMPLE,
        MediaConfig::CONFIG_EXAMPLE,
        OidcConfig::CONFIG_EXAMPLE,
        PresenceConfig::CONFIG_EXAMPLE,
        ReadReceiptConfig::CONFIG_EXAMPLE,
        RtcConfig::CONFIG_EXAMPLE,
        TlsConfig::CONFIG_EXAMPLE,
        TurnConfig::CONFIG_EXAMPLE,
        TypingConfig::CONFIG_EXAMPLE,
        UrlPreviewConfig::CONFIG_EXAMPLE,
        WellKnownConfig::CONFIG_EXAMPLE,
    ] {
        print!("{section}");
    }

    // The shared pool settings have no dependency on the server's configuration macro.
    println!("\n# [db]");
    let defaults = serde_json::to_value(DbConfig::default()).unwrap();
    for (name, value) in defaults.as_object().unwrap() {
        if value.is_null() {
            println!("# {name} is derived when omitted");
        } else {
            println!("# {name} = {value}");
        }
    }
}
