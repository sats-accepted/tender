//! Spec 01, Boundaries & constraints: an error as a surface renders it, with every cause it
//! carries.

use std::error::Error;

/// An error and its sources, outermost first.
pub fn chain(error: &(dyn Error + 'static)) -> Vec<String> {
    std::iter::successors(Some(error), |&e| e.source())
        .map(ToString::to_string)
        .collect()
}

/// An error and its sources, outermost first, on one line.
pub fn causes(error: &(dyn Error + 'static)) -> String {
    chain(error).join(": ")
}

#[cfg(test)]
mod tests {
    use std::fmt;

    use super::*;

    #[derive(Debug)]
    struct Layer(&'static str, Option<Box<Layer>>);

    impl fmt::Display for Layer {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.0)
        }
    }

    impl Error for Layer {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            self.1.as_deref().map(|source| source as _)
        }
    }

    #[test]
    fn an_error_is_rendered_with_its_sources_outermost_first() {
        let error = Layer(
            "starting",
            Some(Box::new(Layer(
                "locking",
                Some(Box::new(Layer("denied", None))),
            ))),
        );
        assert_eq!(causes(&error), "starting: locking: denied");
    }
}
