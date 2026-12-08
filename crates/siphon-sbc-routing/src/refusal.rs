//! Why a call is refused, and how each reason reaches the caller.

/// Why no route was returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RefusalReason {
    /// No candidate carrier has a buy rate for the destination.
    NoRoute,
    /// The customer has no sell rate for the destination.
    NoSellRate,
    /// Carriers had rates, but the margin guard dropped every one.
    NoProfitableRoute,
    /// The destination is not 1 to 15 digits.
    InvalidDestination,
}

impl RefusalReason {
    /// The Q.850 cause value carried in a Reason header or an ISUP release.
    ///
    /// `NoRoute` and `NoSellRate` are cause 3 (no route to destination), `InvalidDestination` is
    /// 28 (address incomplete) and `NoProfitableRoute` is 41 (temporary failure): the call is
    /// refused by policy, not because the number is wrong, and a retry can succeed once a price
    /// changes. RFC 3398 maps cause 41 to 503; it has no row for cause 63 (service or option
    /// unavailable), so that cause would answer 500 by the RFC's default.
    #[must_use]
    pub const fn q850_cause(self) -> u8 {
        match self {
            Self::NoRoute | Self::NoSellRate => 3,
            Self::NoProfitableRoute => 41,
            Self::InvalidDestination => 28,
        }
    }

    /// The SIP status for [`Self::q850_cause`] under RFC 3398 section 7.2.4.1 (ISDN cause to
    /// SIP status): 3 is 404, 41 is 503, 28 is 484.
    #[must_use]
    pub const fn sip_status(self) -> u16 {
        match self {
            Self::NoRoute | Self::NoSellRate => 404,
            Self::NoProfitableRoute => 503,
            Self::InvalidDestination => 484,
        }
    }
}

/// A refusal, as returned in [`crate::Decision::Refused`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refusal {
    /// Why.
    pub reason: RefusalReason,
}

impl Refusal {
    /// The SIP status to answer with.
    #[must_use]
    pub const fn sip_status(&self) -> u16 {
        self.reason.sip_status()
    }

    /// The Q.850 cause to report.
    #[must_use]
    pub const fn q850_cause(&self) -> u8 {
        self.reason.q850_cause()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Known answers from RFC 3398, section 7.2.4.1 ("ISDN Cause Code to Status Code Mapping"),
    /// as fetched from the RFC text:
    ///
    /// ```text
    ///  3  no route to destination              404 Not found
    ///  28 address incomplete                   484 Address incomplete
    ///  41 temporary failure                    503 Service unavailable
    /// ```
    ///
    /// Section 8.2.6.1 is the opposite direction (SIP status to cause) and agrees on the same
    /// pairs: `484 -> 28`, `503 -> 41`. It maps 404 to cause 1, which is why the cause here is
    /// taken from the 7.2.4.1 table, where cause 3 is the row that gives 404.
    #[test]
    fn mappings_match_rfc_3398_known_answers() {
        let rfc_rows: [(u8, u16); 3] = [(3, 404), (28, 484), (41, 503)];
        let reasons = [
            (RefusalReason::NoRoute, 3, 404),
            (RefusalReason::NoSellRate, 3, 404),
            (RefusalReason::NoProfitableRoute, 41, 503),
            (RefusalReason::InvalidDestination, 28, 484),
        ];
        for (reason, cause, status) in reasons {
            assert_eq!(reason.q850_cause(), cause, "{reason:?}");
            assert_eq!(reason.sip_status(), status, "{reason:?}");
            assert!(
                rfc_rows.contains(&(cause, status)),
                "{reason:?}: ({cause}, {status}) is not a row of the RFC table"
            );
            let refusal = Refusal { reason };
            assert_eq!(refusal.q850_cause(), cause);
            assert_eq!(refusal.sip_status(), status);
        }
    }
}
