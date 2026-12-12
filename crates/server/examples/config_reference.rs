//! Render the annotated configuration fields without modifying the checkout.
use palpo::config::*;

fn main() {
    for section in [
        ServerConfig::CONFIG_EXAMPLE,
        AdminConfig::CONFIG_EXAMPLE,
        BlurhashConfig::CONFIG_EXAMPLE,
        CompressionConfig::CONFIG_EXAMPLE,
        DbConfig::CONFIG_EXAMPLE,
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
}
