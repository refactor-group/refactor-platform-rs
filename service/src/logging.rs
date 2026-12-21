use crate::config::Config;
use log::LevelFilter;
use simplelog::{self, CombinedLogger, ConfigBuilder, SharedLogger, TermLogger};

/// Log targets to filter out when not in Trace mode, except their errors. Each entry is a
/// prefix: "tower" also covers tower_sessions and tower_governor, "axum" covers axum_login.
const FILTERED_MODULES: &[&str] = &["sqlx", "sea_orm", "tower", "tracing", "hyper", "axum"];

pub struct Logger {}

impl Logger {
    /// Initializes the global logger with configuration based on the provided Config.
    ///
    /// When the log level is set to Trace, all logs including dependency logs are shown.
    /// For all other log levels, verbose dependency logs are filtered out, but their errors
    /// (a failed session save, a pool timeout) are still logged. Every line names its module.
    pub fn init_logger(config: &Config) {
        let log_level_filter = config.log_level_filter;
        let apply_filters = Self::should_filter_dependencies(log_level_filter);

        let dependency_errors = apply_filters.then(|| {
            Self::terminal(
                LevelFilter::Error.min(log_level_filter),
                Self::dependency_errors_config(),
            )
        });
        let loggers = std::iter::once(Self::terminal(
            log_level_filter,
            Self::build_log_config(apply_filters),
        ))
        .chain(dependency_errors)
        .collect();

        CombinedLogger::init(loggers).expect("Failed to start simplelog");
    }

    /// A logger writing to the terminal at `level` under `config`.
    fn terminal(level: LevelFilter, config: simplelog::Config) -> Box<dyn SharedLogger> {
        TermLogger::new(
            level,
            config,
            simplelog::TerminalMode::Mixed,
            simplelog::ColorChoice::Auto,
        )
    }

    /// The config for [`FILTERED_MODULES`]' own lines, which are logged at Error only.
    fn dependency_errors_config() -> simplelog::Config {
        Self::with_each_filtered_module(ConfigBuilder::add_filter_allow_str)
    }

    /// Determines whether dependency logging should be filtered.
    ///
    /// Returns `false` for Trace level (show all logs), `true` for all other levels.
    fn should_filter_dependencies(level: LevelFilter) -> bool {
        level != LevelFilter::Trace
    }

    /// Builds a simplelog Config with optional module filtering.
    ///
    /// When `apply_filters` is true, logs from noisy dependencies are suppressed.
    fn build_log_config(apply_filters: bool) -> simplelog::Config {
        if apply_filters {
            Self::with_each_filtered_module(ConfigBuilder::add_filter_ignore_str)
        } else {
            Self::base_config().build()
        }
    }

    /// The base config with `add` applied to each of [`FILTERED_MODULES`].
    fn with_each_filtered_module(
        add: for<'a> fn(&'a mut ConfigBuilder, &'static str) -> &'a mut ConfigBuilder,
    ) -> simplelog::Config {
        let mut builder = Self::base_config();
        for module in FILTERED_MODULES {
            add(&mut builder, module);
        }
        builder.build()
    }

    /// RFC 3339 times, and the module on every line, so an error says where it came from.
    fn base_config() -> ConfigBuilder {
        let mut builder = ConfigBuilder::new();
        builder
            .set_time_format_rfc3339()
            .set_target_level(LevelFilter::Error);
        builder
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_filtered_modules_contains_expected_dependencies() {
        // Verify all expected noisy dependencies are in the filter list
        assert!(
            FILTERED_MODULES.contains(&"sqlx"),
            "sqlx should be filtered"
        );
        assert!(
            FILTERED_MODULES.contains(&"sea_orm"),
            "sea_orm should be filtered"
        );
        assert!(
            FILTERED_MODULES.contains(&"tower"),
            "tower should be filtered"
        );
        assert!(
            FILTERED_MODULES.contains(&"tracing"),
            "tracing should be filtered"
        );
        assert!(
            FILTERED_MODULES.contains(&"hyper"),
            "hyper should be filtered"
        );
        assert!(
            FILTERED_MODULES.contains(&"axum"),
            "axum should be filtered"
        );
    }

    #[test]
    fn test_should_filter_dependencies_trace_level_disables_filtering() {
        // Trace level should NOT filter - we want to see everything for deep debugging
        assert!(
            !Logger::should_filter_dependencies(LevelFilter::Trace),
            "Trace level should disable filtering"
        );
    }

    #[test]
    fn test_should_filter_dependencies_other_levels_enable_filtering() {
        // All other levels should filter out noisy dependencies
        assert!(
            Logger::should_filter_dependencies(LevelFilter::Off),
            "Off level should enable filtering"
        );
        assert!(
            Logger::should_filter_dependencies(LevelFilter::Error),
            "Error level should enable filtering"
        );
        assert!(
            Logger::should_filter_dependencies(LevelFilter::Warn),
            "Warn level should enable filtering"
        );
        assert!(
            Logger::should_filter_dependencies(LevelFilter::Info),
            "Info level should enable filtering"
        );
        assert!(
            Logger::should_filter_dependencies(LevelFilter::Debug),
            "Debug level should enable filtering"
        );
    }

    #[test]
    fn test_build_log_config_with_filters_does_not_panic() {
        // Verify building config with filters doesn't panic
        let _config = Logger::build_log_config(true);
    }

    #[test]
    fn test_build_log_config_without_filters_does_not_panic() {
        // Verify building config without filters doesn't panic
        let _config = Logger::build_log_config(false);
    }
}
