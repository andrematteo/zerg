//! [`UriExt`]: a small extension trait for building a URI with a chosen path on
//! top of an existing one's scheme and authority.

use hyper::Uri;

/// Extension methods for [`Uri`].
pub trait UriExt {
    /// Returns a new URI keeping `self`'s scheme and authority (host[:port]) but
    /// replacing the path with `path`. Any path or query already on `self` is
    /// dropped, and exactly one `/` separates authority and path regardless of
    /// whether `path` is given with or without a leading slash.
    ///
    /// ```
    /// # use zerg::UriExt;
    /// # use hyper::Uri;
    /// let base: Uri = "https://api.example.com/ignored".parse().unwrap();
    /// assert_eq!(base.with_path("users").to_string(), "https://api.example.com/users");
    /// assert_eq!(base.with_path("/users").to_string(), "https://api.example.com/users");
    /// ```
    fn with_path(&self, path: impl Into<String>) -> Self;
}

impl UriExt for Uri {
    fn with_path(&self, path: impl Into<String>) -> Self {
        let path = path.into();
        let path = path.strip_prefix('/').unwrap_or(&path);

        // Rebuild from scheme + authority so any existing path/query on `self`
        // is discarded and the separator is always a single '/'.
        let scheme = self.scheme_str().unwrap_or("http");
        let authority = self.authority().map(|a| a.as_str()).unwrap_or("");

        format!("{scheme}://{authority}/{path}")
            .try_into()
            .expect("scheme + authority + path is a valid URI")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_authority_drops_old_path_and_query() {
        let base: Uri = "https://api.example.com:8443/old/path?q=1".parse().unwrap();
        assert_eq!(
            base.with_path("/new").to_string(),
            "https://api.example.com:8443/new"
        );
    }

    #[test]
    fn normalizes_leading_slash() {
        let base: Uri = "https://api.example.com".parse().unwrap();
        assert_eq!(
            base.with_path("users").to_string(),
            base.with_path("/users").to_string()
        );
        assert_eq!(
            base.with_path("users").to_string(),
            "https://api.example.com/users"
        );
    }

    #[test]
    fn root_path() {
        let base: Uri = "https://api.example.com".parse().unwrap();
        assert_eq!(base.with_path("/").to_string(), "https://api.example.com/");
    }

    #[test]
    fn preserves_scheme_and_port() {
        let base: Uri = "http://localhost:9000/x".parse().unwrap();
        assert_eq!(base.with_path("/y").to_string(), "http://localhost:9000/y");
    }
}
