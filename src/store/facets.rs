use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{BTreeSet, HashMap};

type Values = BTreeSet<(u8, String)>;
pub(super) type Delta = [HashMap<String, i64>; 3];

fn values(country: String, languages: String, tags: String) -> Values {
    let mut values = Values::new();
    if !country.is_empty() {
        values.insert((0, country));
    }
    for (kind, text) in [(1, languages), (2, tags)] {
        values.extend(
            text.split(',')
                .filter(|v| !v.is_empty())
                .map(|v| (kind, v.to_owned())),
        );
    }
    values
}

fn accumulate(
    counts: &mut Delta,
    scratch: &mut Vec<(usize, usize)>,
    country: &str,
    languages: &str,
    tags: &str,
    sign: i64,
) {
    if !country.is_empty() {
        if let Some(n) = counts[0].get_mut(country) {
            *n += sign;
        } else {
            counts[0].insert(country.to_owned(), sign);
        }
    }
    for (kind, text) in [(1usize, languages), (2usize, tags)] {
        scratch.clear();
        let bytes = text.as_bytes();
        let mut start = 0;
        for i in 0..=bytes.len() {
            if i == bytes.len() || bytes[i] == b',' {
                if i > start {
                    let token = &text[start..i];
                    if !scratch.iter().any(|&(s, e)| &text[s..e] == token) {
                        scratch.push((start, i));
                    }
                }
                start = i + 1;
            }
        }
        let map = &mut counts[kind];
        for &(s, e) in scratch.iter() {
            let token = &text[s..e];
            if let Some(n) = map.get_mut(token) {
                *n += sign;
            } else {
                map.insert(token.to_owned(), sign);
            }
        }
    }
}

pub(super) fn station_values(conn: &Connection, uuid: &str) -> Result<Values> {
    Ok(conn
        .query_row(
            "SELECT country,languages,tags FROM stations WHERE uuid=?1 AND active=1",
            [uuid],
            |r| Ok(values(r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .unwrap_or_default())
}

pub(super) fn update(conn: &Connection, before: &Values, after: &Values) -> Result<()> {
    let mut delta: Delta = Default::default();
    for (kind, value) in before.difference(after) {
        *delta[usize::from(*kind)].entry(value.clone()).or_default() -= 1;
    }
    for (kind, value) in after.difference(before) {
        *delta[usize::from(*kind)].entry(value.clone()).or_default() += 1;
    }
    apply_delta(conn, delta)
}

/// Compare only changed facet memberships before replacing directory rows.
/// Custom stations win UUID collisions and retain their existing memberships.
pub(super) fn publication_delta(conn: &Connection, initial: bool) -> Result<Delta> {
    let mut delta: Delta = Default::default();
    let mut scratch = Vec::with_capacity(16);
    let queries: &[(&str, i64)] = if initial {
        &[("SELECT country,languages,tags FROM incoming", 1)]
    } else {
        &[
            (
                "SELECT s.country,s.languages,s.tags FROM stations s
              LEFT JOIN incoming i ON i.uuid=s.uuid
              WHERE s.custom=0 AND s.active=1 AND (i.uuid IS NULL OR
                s.country IS NOT i.country OR s.languages IS NOT i.languages OR s.tags IS NOT i.tags)",
                -1,
            ),
            (
                "SELECT i.country,i.languages,i.tags FROM incoming i
              LEFT JOIN stations s ON s.uuid=i.uuid
              WHERE s.uuid IS NULL OR (s.custom=0 AND (s.active<>1 OR
                s.country IS NOT i.country OR s.languages IS NOT i.languages OR s.tags IS NOT i.tags))",
                1,
            ),
        ]
    };
    for &(sql, sign) in queries {
        let mut stmt = conn.prepare(sql)?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let country = row.get_ref(0)?.as_str()?;
            let languages = row.get_ref(1)?.as_str()?;
            let tags = row.get_ref(2)?.as_str()?;
            accumulate(&mut delta, &mut scratch, country, languages, tags, sign);
        }
    }
    Ok(delta)
}

pub(super) fn apply_delta(conn: &Connection, delta: Delta) -> Result<()> {
    for (kind, map) in delta.into_iter().enumerate() {
        let kind = kind as u8;
        for (value, n) in map {
            if n > 0 {
                conn.prepare_cached(
                    "INSERT INTO facets_cache(kind,value,n) VALUES (?1,?2,?3)
                     ON CONFLICT(kind,value) DO UPDATE SET n=n+excluded.n",
                )?
                .execute(params![kind, value, n])?;
            } else if n < 0 {
                conn.prepare_cached("UPDATE facets_cache SET n=n+?3 WHERE kind=?1 AND value=?2")?
                    .execute(params![kind, value, n])?;
                conn.prepare_cached("DELETE FROM facets_cache WHERE kind=?1 AND value=?2 AND n=0")?
                    .execute(params![kind, value])?;
            }
        }
    }
    Ok(())
}

/// Called inside the publication transaction, never for the staging table.
pub(super) fn rebuild(conn: &Connection) -> Result<()> {
    let mut counts: Delta = Default::default();
    let mut scratch = Vec::with_capacity(16);
    let mut stmt = conn.prepare("SELECT country,languages,tags FROM stations WHERE active=1")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let country = row.get_ref(0)?.as_str()?;
        let languages = row.get_ref(1)?.as_str()?;
        let tags = row.get_ref(2)?.as_str()?;
        accumulate(&mut counts, &mut scratch, country, languages, tags, 1);
    }
    conn.execute("DELETE FROM facets_cache", [])?;
    let mut insert = conn.prepare("INSERT INTO facets_cache(kind,value,n) VALUES (?1,?2,?3)")?;
    for (kind, map) in counts.into_iter().enumerate() {
        let kind = kind as u8;
        for (value, n) in map {
            insert.execute(params![kind, value, n])?;
        }
    }
    Ok(())
}
