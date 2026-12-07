//! The Bolt structures CactusDB sends and accepts: tags, field counts and field layouts.
//!
//! A Bolt value that is not a plain PackStream value (a node, a relationship, a path, a date, a
//! point, ...) travels as a PackStream *structure*: a one-byte tag and a fixed list of fields. This
//! module is the single definition of those shapes. The server uses it to write results and read
//! parameters; the Rust client uses it to read results and write parameters; neither repeats a tag
//! or a field position.
//!
//! Only the shapes live here. Turning them into engine values (server) or client values (client)
//! stays with each side.
//!
//! The layouts are those of Bolt 5.4 to 5.8, the versions the server speaks:
//!
//! | Structure | Tag | Fields |
//! |---|---|---|
//! | [`Kind::Node`] | `N` (0x4E) | id, labels, properties, element id |
//! | [`Kind::Relationship`] | `R` (0x52) | id, start id, end id, type, properties, element id, start element id, end element id |
//! | [`Kind::UnboundRelationship`] | `r` (0x72) | id, type, properties, element id |
//! | [`Kind::Path`] | `P` (0x50) | nodes, relationships (unbound), sequence |
//! | [`Kind::Date`] | `D` (0x44) | days since 1970-01-01 |
//! | [`Kind::Time`] | `T` (0x54) | nanoseconds of day (local), time zone offset in seconds |
//! | [`Kind::LocalTime`] | `t` (0x74) | nanoseconds of day |
//! | [`Kind::DateTime`] | `I` (0x49) | seconds since the epoch (UTC), nanoseconds, time zone offset in seconds |
//! | [`Kind::DateTimeZoneId`] | `i` (0x69) | seconds since the epoch (UTC), nanoseconds, time zone id |
//! | [`Kind::LocalDateTime`] | `d` (0x64) | seconds since the epoch (as local time), nanoseconds |
//! | [`Kind::Duration`] | `E` (0x45) | months, days, seconds, nanoseconds |
//! | [`Kind::Point2D`] | `X` (0x58) | srid, x, y |
//! | [`Kind::Point3D`] | `Y` (0x59) | srid, x, y, z |
//!
//! Field positions are in the per-structure modules ([`node`], [`relationship`], ...).

/// The tag byte of every structure.
pub mod tag {
    /// A node.
    pub const NODE: u8 = 0x4E;
    /// A relationship with its start and end nodes.
    pub const REL: u8 = 0x52;
    /// A relationship without its end points, as found inside a path.
    pub const UNBOUND_REL: u8 = 0x72;
    /// A path.
    pub const PATH: u8 = 0x50;
    /// A date.
    pub const DATE: u8 = 0x44;
    /// A time of day with a time zone offset.
    pub const TIME: u8 = 0x54;
    /// A time of day without a time zone.
    pub const LOCAL_TIME: u8 = 0x74;
    /// A date and time with a time zone offset.
    pub const DATE_TIME: u8 = 0x49;
    /// A date and time with a named time zone.
    pub const DATE_TIME_ZONE_ID: u8 = 0x69;
    /// A date and time without a time zone.
    pub const LOCAL_DATE_TIME: u8 = 0x64;
    /// A duration.
    pub const DURATION: u8 = 0x45;
    /// A two-dimensional point.
    pub const POINT_2D: u8 = 0x58;
    /// A three-dimensional point.
    pub const POINT_3D: u8 = 0x59;
}

/// The number of fields of every structure.
pub mod fields {
    /// Fields of a node.
    pub const NODE: usize = 4;
    /// Fields of a relationship.
    pub const REL: usize = 8;
    /// Fields of an unbound relationship.
    pub const UNBOUND_REL: usize = 4;
    /// Fields of a path.
    pub const PATH: usize = 3;
    /// Fields of a date.
    pub const DATE: usize = 1;
    /// Fields of a time.
    pub const TIME: usize = 2;
    /// Fields of a local time.
    pub const LOCAL_TIME: usize = 1;
    /// Fields of a date-time with an offset.
    pub const DATE_TIME: usize = 3;
    /// Fields of a date-time with a zone id.
    pub const DATE_TIME_ZONE_ID: usize = 3;
    /// Fields of a local date-time.
    pub const LOCAL_DATE_TIME: usize = 2;
    /// Fields of a duration.
    pub const DURATION: usize = 4;
    /// Fields of a 2D point.
    pub const POINT_2D: usize = 3;
    /// Fields of a 3D point.
    pub const POINT_3D: usize = 4;
}

/// Field positions of a node.
pub mod node {
    /// The integer id.
    pub const ID: usize = 0;
    /// A list of label strings.
    pub const LABELS: usize = 1;
    /// A map of properties.
    pub const PROPERTIES: usize = 2;
    /// The element id (a string).
    pub const ELEMENT_ID: usize = 3;
}

/// Field positions of a relationship.
pub mod relationship {
    /// The integer id.
    pub const ID: usize = 0;
    /// The integer id of the start node.
    pub const START_ID: usize = 1;
    /// The integer id of the end node.
    pub const END_ID: usize = 2;
    /// The relationship type (a string).
    pub const TYPE: usize = 3;
    /// A map of properties.
    pub const PROPERTIES: usize = 4;
    /// The element id (a string).
    pub const ELEMENT_ID: usize = 5;
    /// The element id of the start node.
    pub const START_ELEMENT_ID: usize = 6;
    /// The element id of the end node.
    pub const END_ELEMENT_ID: usize = 7;
}

/// Field positions of an unbound relationship (a relationship inside a path).
pub mod unbound_relationship {
    /// The integer id.
    pub const ID: usize = 0;
    /// The relationship type (a string).
    pub const TYPE: usize = 1;
    /// A map of properties.
    pub const PROPERTIES: usize = 2;
    /// The element id (a string).
    pub const ELEMENT_ID: usize = 3;
}

/// Field positions of a path.
pub mod path {
    /// A list of the distinct nodes of the path.
    pub const NODES: usize = 0;
    /// A list of the distinct (unbound) relationships of the path.
    pub const RELATIONSHIPS: usize = 1;
    /// The walk: pairs of (relationship step, node index); see [`encode_step`](super::encode_step).
    pub const SEQUENCE: usize = 2;
}

/// Field positions of a date.
pub mod date {
    /// Days since 1970-01-01.
    pub const DAYS: usize = 0;
}

/// Field positions of a time with an offset.
pub mod time {
    /// Nanoseconds since midnight, local time.
    pub const NANOS: usize = 0;
    /// The time zone offset in seconds.
    pub const OFFSET_SECONDS: usize = 1;
}

/// Field positions of a local time.
pub mod local_time {
    /// Nanoseconds since midnight.
    pub const NANOS: usize = 0;
}

/// Field positions of a date-time with an offset.
pub mod date_time {
    /// Seconds since the epoch, in UTC.
    pub const SECONDS: usize = 0;
    /// The nanosecond part, 0 to 999,999,999.
    pub const NANOS: usize = 1;
    /// The time zone offset in seconds.
    pub const OFFSET_SECONDS: usize = 2;
}

/// Field positions of a date-time with a named time zone.
pub mod date_time_zone_id {
    /// Seconds since the epoch, in UTC.
    pub const SECONDS: usize = 0;
    /// The nanosecond part, 0 to 999,999,999.
    pub const NANOS: usize = 1;
    /// The time zone id, e.g. `Europe/Paris` (a string).
    pub const ZONE_ID: usize = 2;
}

/// Field positions of a local date-time.
pub mod local_date_time {
    /// Seconds since the epoch, reading the local time as if it were UTC.
    pub const SECONDS: usize = 0;
    /// The nanosecond part, 0 to 999,999,999.
    pub const NANOS: usize = 1;
}

/// Field positions of a duration.
pub mod duration {
    /// Months.
    pub const MONTHS: usize = 0;
    /// Days.
    pub const DAYS: usize = 1;
    /// Seconds.
    pub const SECONDS: usize = 2;
    /// The nanosecond part.
    pub const NANOS: usize = 3;
}

/// Field positions of a point; 3D points add `Z`.
pub mod point {
    /// The spatial reference system id.
    pub const SRID: usize = 0;
    /// The x (or longitude) coordinate.
    pub const X: usize = 1;
    /// The y (or latitude) coordinate.
    pub const Y: usize = 2;
    /// The z coordinate, 3D points only.
    pub const Z: usize = 3;
}

/// The structures CactusDB knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A node.
    Node,
    /// A relationship with its end points.
    Relationship,
    /// A relationship without its end points (inside a path).
    UnboundRelationship,
    /// A path.
    Path,
    /// A date.
    Date,
    /// A time of day with an offset.
    Time,
    /// A time of day without a time zone.
    LocalTime,
    /// A date and time with an offset.
    DateTime,
    /// A date and time with a named time zone.
    DateTimeZoneId,
    /// A date and time without a time zone.
    LocalDateTime,
    /// A duration.
    Duration,
    /// A two-dimensional point.
    Point2D,
    /// A three-dimensional point.
    Point3D,
}

impl Kind {
    /// Every kind, in the order of the table in the module documentation.
    pub const ALL: [Kind; 13] = [
        Kind::Node,
        Kind::Relationship,
        Kind::UnboundRelationship,
        Kind::Path,
        Kind::Date,
        Kind::Time,
        Kind::LocalTime,
        Kind::DateTime,
        Kind::DateTimeZoneId,
        Kind::LocalDateTime,
        Kind::Duration,
        Kind::Point2D,
        Kind::Point3D,
    ];

    /// The kind with this tag byte, or `None` for a tag CactusDB does not know.
    pub const fn from_tag(tag: u8) -> Option<Kind> {
        Some(match tag {
            tag::NODE => Kind::Node,
            tag::REL => Kind::Relationship,
            tag::UNBOUND_REL => Kind::UnboundRelationship,
            tag::PATH => Kind::Path,
            tag::DATE => Kind::Date,
            tag::TIME => Kind::Time,
            tag::LOCAL_TIME => Kind::LocalTime,
            tag::DATE_TIME => Kind::DateTime,
            tag::DATE_TIME_ZONE_ID => Kind::DateTimeZoneId,
            tag::LOCAL_DATE_TIME => Kind::LocalDateTime,
            tag::DURATION => Kind::Duration,
            tag::POINT_2D => Kind::Point2D,
            tag::POINT_3D => Kind::Point3D,
            _ => return None,
        })
    }

    /// The tag byte of this kind.
    pub const fn tag(self) -> u8 {
        match self {
            Kind::Node => tag::NODE,
            Kind::Relationship => tag::REL,
            Kind::UnboundRelationship => tag::UNBOUND_REL,
            Kind::Path => tag::PATH,
            Kind::Date => tag::DATE,
            Kind::Time => tag::TIME,
            Kind::LocalTime => tag::LOCAL_TIME,
            Kind::DateTime => tag::DATE_TIME,
            Kind::DateTimeZoneId => tag::DATE_TIME_ZONE_ID,
            Kind::LocalDateTime => tag::LOCAL_DATE_TIME,
            Kind::Duration => tag::DURATION,
            Kind::Point2D => tag::POINT_2D,
            Kind::Point3D => tag::POINT_3D,
        }
    }

    /// The number of fields this kind has.
    pub const fn field_count(self) -> usize {
        match self {
            Kind::Node => fields::NODE,
            Kind::Relationship => fields::REL,
            Kind::UnboundRelationship => fields::UNBOUND_REL,
            Kind::Path => fields::PATH,
            Kind::Date => fields::DATE,
            Kind::Time => fields::TIME,
            Kind::LocalTime => fields::LOCAL_TIME,
            Kind::DateTime => fields::DATE_TIME,
            Kind::DateTimeZoneId => fields::DATE_TIME_ZONE_ID,
            Kind::LocalDateTime => fields::LOCAL_DATE_TIME,
            Kind::Duration => fields::DURATION,
            Kind::Point2D => fields::POINT_2D,
            Kind::Point3D => fields::POINT_3D,
        }
    }

    /// The name used in error messages (`"Node"`, `"DateTimeZoneId"`, ...).
    pub const fn name(self) -> &'static str {
        match self {
            Kind::Node => "Node",
            Kind::Relationship => "Relationship",
            Kind::UnboundRelationship => "UnboundRelationship",
            Kind::Path => "Path",
            Kind::Date => "Date",
            Kind::Time => "Time",
            Kind::LocalTime => "LocalTime",
            Kind::DateTime => "DateTime",
            Kind::DateTimeZoneId => "DateTimeZoneId",
            Kind::LocalDateTime => "LocalDateTime",
            Kind::Duration => "Duration",
            Kind::Point2D => "Point2D",
            Kind::Point3D => "Point3D",
        }
    }

    /// True for nodes, relationships, unbound relationships and paths.
    pub const fn is_graph_entity(self) -> bool {
        matches!(
            self,
            Kind::Node | Kind::Relationship | Kind::UnboundRelationship | Kind::Path
        )
    }

    /// True for the date, time, date-time and duration structures.
    pub const fn is_temporal(self) -> bool {
        matches!(
            self,
            Kind::Date
                | Kind::Time
                | Kind::LocalTime
                | Kind::DateTime
                | Kind::DateTimeZoneId
                | Kind::LocalDateTime
                | Kind::Duration
        )
    }

    /// True for the two point structures.
    pub const fn is_point(self) -> bool {
        matches!(self, Kind::Point2D | Kind::Point3D)
    }
}

/// Encodes one relationship step of a path's `sequence`.
///
/// A path lists each distinct node and relationship once and then the walk as pairs of
/// `(relationship step, node index)`. `rel_index` is the 0-based position in the path's
/// relationship list; the step is that position plus one, so that it can carry a sign: negative
/// when the relationship was walked against its direction.
pub const fn encode_step(rel_index: usize, forward: bool) -> i64 {
    let step = rel_index as i64 + 1;
    if forward { step } else { -step }
}

/// Decodes a relationship step of a path's `sequence` into `(rel_index, forward)`.
///
/// Returns `None` for a step that is not valid: zero, or a magnitude that does not fit an index.
pub const fn decode_step(step: i64) -> Option<(usize, bool)> {
    if step == 0 || step == i64::MIN {
        return None;
    }
    Some((step.unsigned_abs() as usize - 1, step > 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_round_trips_through_its_tag_and_the_tags_are_distinct() {
        let mut seen = std::collections::HashSet::new();
        for k in Kind::ALL {
            assert_eq!(Kind::from_tag(k.tag()), Some(k), "{}", k.name());
            assert!(seen.insert(k.tag()), "duplicate tag for {}", k.name());
            assert!(k.field_count() >= 1);
        }
        assert_eq!(seen.len(), 13);
        assert_eq!(Kind::from_tag(0x01), None);
        assert_eq!(Kind::from_tag(0x00), None);
    }

    #[test]
    fn tags_are_the_ascii_letters_of_the_bolt_specification() {
        assert_eq!([tag::NODE, tag::REL, tag::UNBOUND_REL, tag::PATH], *b"NRrP");
        assert_eq!(
            [tag::DATE, tag::TIME, tag::LOCAL_TIME, tag::DATE_TIME],
            *b"DTtI"
        );
        assert_eq!(
            [tag::DATE_TIME_ZONE_ID, tag::LOCAL_DATE_TIME, tag::DURATION],
            *b"idE"
        );
        assert_eq!([tag::POINT_2D, tag::POINT_3D], *b"XY");
    }

    #[test]
    fn field_counts_match_the_position_modules() {
        assert_eq!(fields::NODE, node::ELEMENT_ID + 1);
        assert_eq!(fields::REL, relationship::END_ELEMENT_ID + 1);
        assert_eq!(fields::UNBOUND_REL, unbound_relationship::ELEMENT_ID + 1);
        assert_eq!(fields::PATH, path::SEQUENCE + 1);
        assert_eq!(fields::DATE, date::DAYS + 1);
        assert_eq!(fields::TIME, time::OFFSET_SECONDS + 1);
        assert_eq!(fields::LOCAL_TIME, local_time::NANOS + 1);
        assert_eq!(fields::DATE_TIME, date_time::OFFSET_SECONDS + 1);
        assert_eq!(fields::DATE_TIME_ZONE_ID, date_time_zone_id::ZONE_ID + 1);
        assert_eq!(fields::LOCAL_DATE_TIME, local_date_time::NANOS + 1);
        assert_eq!(fields::DURATION, duration::NANOS + 1);
        assert_eq!(fields::POINT_2D, point::Y + 1);
        assert_eq!(fields::POINT_3D, point::Z + 1);
    }

    #[test]
    fn classification() {
        let entities = Kind::ALL.iter().filter(|k| k.is_graph_entity()).count();
        let temporals = Kind::ALL.iter().filter(|k| k.is_temporal()).count();
        let points = Kind::ALL.iter().filter(|k| k.is_point()).count();
        assert_eq!((entities, temporals, points), (4, 7, 2));
    }

    #[test]
    fn path_steps_round_trip_and_carry_the_direction() {
        assert_eq!(encode_step(0, true), 1);
        assert_eq!(encode_step(0, false), -1);
        assert_eq!(encode_step(4, false), -5);
        for ix in [0usize, 1, 2, 1000] {
            for forward in [true, false] {
                assert_eq!(decode_step(encode_step(ix, forward)), Some((ix, forward)));
            }
        }
        assert_eq!(decode_step(0), None, "step 0 is not a relationship");
        assert_eq!(decode_step(i64::MIN), None);
    }
}
