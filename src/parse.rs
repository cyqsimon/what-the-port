use std::{
    iter,
    ops::{Deref, RangeInclusive},
    sync::{Arc, LazyLock},
};

use color_eyre::eyre::{bail, OptionExt};
use ego_tree::NodeRef;
use itertools::Itertools;
use log::{error, info, trace, warn};
use regex::Regex;
use scraper::{node::Element, CaseSensitivity, ElementRef, Html, Node, Selector};
use serde::Serialize;
use serde_with::{serde_as, DisplayFromStr};

use crate::{
    consts::ORIGIN_BASE_URL,
    store::{PortDatabase, PortRangeInfo, PortType},
};

/// Parse the Wikipedia port list page from its HTML source.
pub fn parse_page(html_str: &str) -> color_eyre::Result<PortDatabase> {
    let document = Html::parse_document(html_str);

    let table_selector = Selector::parse(".wikitable.sortable").unwrap();

    let list = document
        .select(&table_selector)
        .map(|table| parse_table(table))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .flatten()
        .collect_vec();

    Ok(PortDatabase(list))
}

static CELL_SELECTOR: LazyLock<Selector> = LazyLock::new(|| Selector::parse("td").unwrap());
static ROW_SELECTOR: LazyLock<Selector> = LazyLock::new(|| Selector::parse("tbody>tr").unwrap());

/// Parse a table that contains a list of ports with their descriptions.
fn parse_table(table: ElementRef<'_>) -> color_eyre::Result<Vec<PortRangeInfo>> {
    // sanity check
    if table.value().name() != "table" {
        bail!("A port table should be a `table` element")
    }

    let mut list: Vec<PortRangeInfo> = vec![];

    let mut rows = table.select(&ROW_SELECTOR).peekable();

    // the first row could be the header (contains only `th`s)
    if rows
        .peek()
        .ok_or_eyre("Table has 0 rows")?
        .select(&CELL_SELECTOR)
        .next()
        .is_none()
    {
        // if so, ignore the first row
        let _ = rows.next();
    }

    // parse all rows
    while rows.peek().is_some() {
        match parse_single_port_range_rows(&mut rows) {
            Ok(new_items) => {
                assert!(!new_items.is_empty());
                assert!(new_items.iter().map(|info| &info.number).all_equal());

                // check mergeable
                let range = &new_items[0].number;
                if list.iter().any(|info| &info.number == range) {
                    info!(
                        "Port range {}-{} is seen multiple times and can be merged",
                        range.start(),
                        range.end(),
                    );
                }

                list.extend(new_items);
            }
            Err(err) => error!("{err}"),
        }
    }

    Ok(list)
}

/// Parse one or more rows that share a single port range cell.
fn parse_single_port_range_rows<'a>(
    mut row_it: impl Iterator<Item = ElementRef<'a>>,
) -> color_eyre::Result<Vec<PortRangeInfo>> {
    let Some(row) = row_it.next() else {
        bail!("No more rows to parse")
    };
    let mut cells = row.select(&CELL_SELECTOR).collect_vec().into_iter();

    // parse port range
    let range_cell = cells.next().ok_or_eyre("Encountered an empty row")?;
    let (range, span) = parse_port_range(range_cell)?;

    let mut list = vec![];

    // parse this row
    let info = parse_row_info(range.clone(), cells)?;
    list.push(info);

    // parse subsequent rows in multi-row case
    let multi_rows = (1..span)
        .map(|_| {
            let row = row_it
                .next()
                .ok_or_eyre("No more rows while parsing a multi-row port")?;
            let cells = row.select(&CELL_SELECTOR).collect_vec().into_iter();
            parse_row_info(range.clone(), cells)
        })
        // don't short-circuit on error, so that all rows of this port are consumed
        .collect::<Vec<_>>()
        .into_iter()
        .collect::<Result<Vec<_>, _>>()?;
    list.extend(multi_rows);

    Ok(list)
}

/// Parse a cell that contains the port range, in the first column of the table.
///
/// Returns the port range and the row span in a tuple.
fn parse_port_range(cell: ElementRef<'_>) -> color_eyre::Result<(RangeInclusive<u16>, usize)> {
    // sanity check
    if cell.value().name() != "td" {
        bail!("A port range cell should be a `td` element");
    }

    let span = match cell.attr("rowspan") {
        Some(n) => n.parse()?,
        None => 1,
    };

    let sanitised_range_str = cell
        .children()
        // remove superscripts
        .filter(|n| {
            if let Node::Element(el) = n.value() {
                el.name() != "sup"
            } else {
                true
            }
        })
        .map(|n| get_text_from_node(&n, true))
        .collect::<String>();
    trace!("parsing {sanitised_range_str}");
    let port_range = match sanitised_range_str.split_once(['-', '–']) {
        Some((start, end)) => {
            let start = start.parse()?;
            let end = end.parse()?;
            start..=end
        }
        None => {
            let port = sanitised_range_str.parse()?;
            port..=port
        }
    };

    Ok((port_range, span))
}

/// Parse a row excluding the cell that contains the port range. The port range
/// parsing is handled by [`parse_port_range`] separately because there are cases
/// where a port has multiple uses and therefore has multiple rows.
fn parse_row_info<'a, I>(
    port_range: RangeInclusive<u16>,
    cells: I,
) -> color_eyre::Result<PortRangeInfo>
where
    I: DoubleEndedIterator<Item = ElementRef<'a>>,
{
    // old implementation was to read the last cell as description
    // and use the remaining cells as port type
    // but this approach does not handle extraneous cells well
    // see revision 1248795838, port 9876

    // check empty row
    let mut cells = cells.peekable();
    if cells.peek().is_none() {
        bail!("Encountered an empty row in `parse_row_info`");
    }

    // TCP, UDP, SCTP, DCCP
    let mut port_types = [PortType::Unused; 4];
    let mut types_it = port_types.iter_mut();
    let mut span_count_sum = 0usize;
    while span_count_sum < 4 {
        let cell = cells
            .next()
            .ok_or_eyre("Ran out of port type cells before they span 4")?;
        let span = match cell.attr("colspan") {
            Some(n) => n.parse()?,
            None => 1,
        };
        span_count_sum += span;
        let type_ = cell.try_into()?;
        for _ in 0..span {
            *types_it.next().ok_or_eyre("Port type cells span > 4")? = type_;
        }
    }

    // description
    let description_cell = cells.next().ok_or_eyre("Row has no description cell")?;
    let rich_description = parse_rich_text_cell(description_cell)?;
    if rich_description.is_empty() {
        warn!(
            "Ports {}-{} contain a row with empty description",
            port_range.start(),
            port_range.end(),
        );
    }

    Ok(PortRangeInfo {
        number: port_range,
        tcp_type: port_types[0],
        udp_type: port_types[1],
        sctp_type: port_types[2],
        dccp_type: port_types[3],
        rich_description,
    })
}

/// All known kinds of content in a rich text cell.
///
/// A cell may contain multiple different kinds concatenated together.
#[serde_as]
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RichTextSpan {
    /// Plain text segment.
    Text { text: String },
    /// Abbreviation.
    Abbreviation { short: String, long: Option<String> },
    /// Code block.
    Code { text: String },
    /// A link to somewhere within the same origin.
    SiteLink { text: String, link: String },
    /// A link to somewhere within the same origin that does not yet exist.
    SiteLinkNonExistent { text: String, link: String },
    /// A link to somewhere external.
    ExternalLink { text: String, link: String },
    /// A link to a note in superscript, e.g. `[note 1]`.
    ///
    /// Always an ID on the same page.
    Note { number: usize, note_id: String },
    /// A link to a reference in superscript, e.g. `[69]`.
    ///
    /// Always an ID on the same page.
    Reference { number: usize, ref_id: String },
    /// A link to an annotation in superscript, e.g. `[jargon]`.
    ///
    /// Always a site link.
    Annotation { text: String, link: String },
    /// A subscript.
    Subscript { text: String },
    /// A span of unknown type.
    Unknown {
        text: String,
        #[serde_as(as = "DisplayFromStr")]
        // we use `Arc` here so that we can `#[derive(Clone)]`
        err: Arc<color_eyre::Report>,
    },
}
impl RichTextSpan {
    fn parse(node: NodeRef<Node>) -> Vec<Self> {
        /// Helper function to simplify error handling.
        ///
        /// - Returns an empty list if the node is a known type but should be ignored.
        /// - Returns a one-item list in most scenarios.
        /// - May return a multi-item list when we need to recurse.
        /// - Returns `Err(...)` if the node is unknown or is known but has unexpected format.
        fn parse_impl(node: NodeRef<Node>) -> color_eyre::Result<Vec<RichTextSpan>> {
            use CaseSensitivity::CaseSensitive as Cased;
            use RichTextSpan as Span;

            let span =
                match node.value() {
                    n @ Node::Document
                    | n @ Node::Fragment
                    | n @ Node::Doctype(_)
                    | n @ Node::ProcessingInstruction(_) => {
                        bail!("Encountered an unexpected node: {n:?}")
                    }
                    // ignore comment
                    Node::Comment(_) => vec![],
                    // plain text
                    Node::Text(txt) => {
                        // many (if not all) description cells have a trailing newline
                        let text = txt.replace('\n', "");
                        if text.is_empty() {
                            vec![]
                        } else {
                            vec![Span::Text { text }]
                        }
                    }
                    // ignore linebreaks
                    Node::Element(el) if el.name() == "br" => {
                        trace!("Ignoring `<br>`");
                        vec![]
                    }
                    // ignore non-display tags
                    // see rev 1328868668: ports 225–241, 249–255
                    Node::Element(el) if matches!(el.name(), "style" | "link") => {
                        trace!("Ignoring `<{}>`", el.name());
                        vec![]
                    }
                    // ignore tags with no semantic significance and recurse
                    Node::Element(el) if matches!(el.name(), "span" | "b" | "i") => {
                        trace!("Transparently recursing into `<{}>`", el.name());
                        node.children()
                            .map(parse_impl)
                            .collect::<Result<Vec<_>, _>>()?
                            .into_iter()
                            .flatten()
                            .collect()
                    }
                    // abbreviations
                    Node::Element(el) if el.name() == "abbr" => {
                        let short = get_text_from_node(&node, false);
                        let long = el.attr("title").map(ToOwned::to_owned);
                        vec![Span::Abbreviation { short, long }]
                    }
                    // code blocks
                    Node::Element(el) if el.name() == "code" => {
                        let text = get_text_from_node(&node, false);
                        vec![Span::Code { text }]
                    }
                    // links
                    Node::Element(el) if el.name() == "a" => {
                        let text = get_text_from_node(&node, false);
                        let link = get_link_from_element_normalised(el)?;

                        let span = if el.has_class("new", Cased) {
                            Span::SiteLinkNonExistent { text, link }
                        } else if el.has_class("external", Cased) {
                            Span::ExternalLink { text, link }
                        } else {
                            Span::SiteLink { text, link }
                        };
                        vec![span]
                    }
                    // superscripts
                    Node::Element(el) if el.name() == "sup" => 'el: {
                        if el.has_class("update", Cased) {
                            // ignore hidden `update` annotations
                            break 'el vec![];
                        }

                        let text = get_text_from_node(&node, false);

                        if el.has_class("Inline-Template", Cased) {
                            let Some(link_el) = node
                                .descendants()
                                .find_map(|n| n.value().as_element().filter(|el| el.name() == "a"))
                            else {
                                bail!("Encountered an annotation without a link");
                            };
                            let link = get_link_from_element_normalised(link_el)?;
                            break 'el vec![Span::Annotation { text, link }];
                        }

                        if el.has_class("reference", Cased) {
                            static REF_REGEX: LazyLock<Regex> =
                                LazyLock::new(|| Regex::new(r"\[(\d+)\]").unwrap());
                            if let Some(caps) = REF_REGEX.captures(&text) {
                                let number = caps.get(1).unwrap().as_str().parse()?;
                                let Some(link_el) = node.descendants().find_map(|n| {
                                    n.value().as_element().filter(|el| el.name() == "a")
                                }) else {
                                    bail!("Encountered a reference without a link");
                                };
                                let ref_id = get_link_from_element_normalised(link_el)?
                                    .trim_start_matches('#')
                                    .into();
                                break 'el vec![Span::Reference { number, ref_id }];
                            }

                            static NOTE_REGEX: LazyLock<Regex> =
                                LazyLock::new(|| Regex::new(r"\[note (\d+)\]").unwrap());
                            if let Some(caps) = NOTE_REGEX.captures(&text) {
                                let number = caps.get(1).unwrap().as_str().parse()?;
                                let Some(link_el) = node.descendants().find_map(|n| {
                                    n.value().as_element().filter(|el| el.name() == "a")
                                }) else {
                                    bail!("Encountered a note without a link");
                                };
                                let note_id = get_link_from_element_normalised(link_el)?
                                    .trim_start_matches('#')
                                    .into();
                                break 'el vec![Span::Note { number, note_id }];
                            }
                        }

                        bail!("Encountered an unknown superscript item")
                    }
                    // subscripts
                    Node::Element(el) if el.name() == "sub" => {
                        let text = get_text_from_node(&node, false);
                        vec![Span::Subscript { text }]
                    }
                    Node::Element(el) => bail!("Encountered an unknown tag: {el:?}"),
                };

            Ok(span)
        }

        parse_impl(node).unwrap_or_else(|err| {
            warn!("{err}");
            vec![Self::Unknown {
                text: get_text_from_node(&node, false),
                err: Arc::new(err),
            }]
        })
    }

    /// Get the displayed text, excluding all known kinds of superscript.
    pub fn normal_text(&self) -> Option<&str> {
        match self {
            Self::Text { text } => Some(text),
            Self::Abbreviation { short, .. } => Some(short),
            Self::Code { text } => Some(text),
            Self::SiteLink { text, .. }
            | Self::SiteLinkNonExistent { text, .. }
            | Self::ExternalLink { text, .. } => Some(text),
            Self::Note { .. } | Self::Reference { .. } | Self::Annotation { .. } => None,
            Self::Subscript { text } => Some(text),
            Self::Unknown { text, .. } => Some(text),
        }
    }

    /// Check if this span contains the search term.
    ///
    /// This match is case-insensitive.
    pub fn matches_search(
        &self,
        search: impl AsRef<str>,
        include_links: bool,
        include_notes_and_references: bool,
    ) -> bool {
        let search = search.as_ref().to_lowercase();

        // eligible search scope
        let search_scope = match self {
            Self::Text { text } | Self::Code { text } | Self::Subscript { text } => vec![text],
            Self::Abbreviation { short, long } => iter::once(short).chain(long.as_ref()).collect(),
            Self::SiteLink { text, link }
            | Self::SiteLinkNonExistent { text, link }
            | Self::ExternalLink { text, link } => {
                // link text is always shown
                iter::once(text)
                    .chain(include_links.then_some(link))
                    .collect()
            }
            Self::Note { note_id: id, .. } | Self::Reference { ref_id: id, .. } => {
                include_notes_and_references
                    .then_some(id)
                    .into_iter()
                    .collect()
            }
            Self::Annotation { .. } => vec![], // annotations are not helpful
            Self::Unknown { text, .. } => vec![text],
        };

        // matches if found anywhere in search scope
        search_scope
            .into_iter()
            .any(|t| t.to_lowercase().contains(&search))
    }
}

pub fn parse_rich_text_cell(cell: ElementRef<'_>) -> color_eyre::Result<Vec<RichTextSpan>> {
    // sanity check
    if cell.value().name() != "td" {
        bail!("A rich text cell should be a `td` element");
    }

    let spans = cell.children().flat_map(RichTextSpan::parse).collect();
    Ok(spans)
}

/// Utility function to recursively get all text from a node.
fn get_text_from_node<'a, N>(node: N, trim: bool) -> String
where
    N: Deref<Target = NodeRef<'a, Node>>,
{
    node.descendants()
        .filter_map(|d| d.value().as_text())
        .map(|t| if trim { t.trim() } else { t.deref() })
        .collect()
}

/// Utility function to get a link from an `a` element.
///
/// Normalise by appending [`ORIGIN_BASE_URL`] if missing origin.
fn get_link_from_element_normalised(el: &Element) -> color_eyre::Result<String> {
    // sanity check
    if el.name() != "a" {
        bail!("A link should be an `a` element");
    }

    let link_raw = el
        .attr("href")
        .ok_or_eyre("Element has no `href` attribute")?;

    let link = if link_raw.starts_with('/') {
        format!("{ORIGIN_BASE_URL}{link_raw}")
    } else {
        link_raw.to_owned()
    };

    Ok(link)
}
