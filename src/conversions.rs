//! This module contains the logic for converting between different data models.

#![deny(clippy::all)]

use crate::client::AlgoliaHit;
use crate::models::HnItem;

/// A trait for converting an object to an `HnItem`.
pub trait ConvertibleToHnItem {
    /// Converts the object to an `HnItem`.
    fn convert_to_hn_item(&self) -> Option<HnItem>;
}

impl ConvertibleToHnItem for AlgoliaHit {
    fn convert_to_hn_item(&self) -> Option<HnItem> {
        let object_id = self.object_id.trim();
        if object_id.is_empty() {
            return None;
        }

        let title = self.title.as_deref()?.trim();
        if title.is_empty() {
            return None;
        }

        let comments_url = format!("https://news.ycombinator.com/item?id={object_id}");
        let article_url = self
            .url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .unwrap_or(&comments_url);
        let points = self.points.unwrap_or(0);
        let num_comments = self.num_comments.unwrap_or(0);

        let snippet = format!(
            "Article URL: {article_url}\nComments URL: {comments_url}\nPoints: {points}\n# Comments: {num_comments}"
        );

        Some(HnItem::new(title, &snippet, &comments_url))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_converts_algolia_hit_to_hn_item() {
        let hit = AlgoliaHit {
            object_id: "50790743".to_string(),
            title: Some("Pelican Ride".to_string()),
            url: Some("https://example.com/pelican".to_string()),
            points: Some(637),
            num_comments: Some(140),
        };

        let hn_item = hit.convert_to_hn_item().unwrap();
        assert_eq!(hn_item.title, "Pelican Ride");
        assert_eq!(hn_item.guid, "https://news.ycombinator.com/item?id=50790743");
        assert_eq!(
            hn_item.snippet,
            "Article URL: https://example.com/pelican\nComments URL: https://news.ycombinator.com/item?id=50790743\nPoints: 637\n# Comments: 140"
        );
    }

    #[test]
    fn it_falls_back_to_comments_url_when_article_url_is_missing() {
        let hit = AlgoliaHit {
            object_id: "12345".to_string(),
            title: Some("Ask HN: Example".to_string()),
            url: None,
            points: Some(512),
            num_comments: Some(88),
        };

        let hn_item = hit.convert_to_hn_item().unwrap();
        assert_eq!(hn_item.guid, "https://news.ycombinator.com/item?id=12345");
        assert_eq!(
            hn_item.snippet,
            "Article URL: https://news.ycombinator.com/item?id=12345\nComments URL: https://news.ycombinator.com/item?id=12345\nPoints: 512\n# Comments: 88"
        );
    }

    #[test]
    fn it_returns_none_when_title_or_object_id_is_missing() {
        let missing_title = AlgoliaHit {
            object_id: "12345".to_string(),
            title: None,
            url: Some("https://example.com".to_string()),
            points: Some(500),
            num_comments: Some(10),
        };
        assert_eq!(missing_title.convert_to_hn_item(), None);

        let empty_id = AlgoliaHit {
            object_id: "   ".to_string(),
            title: Some("Title".to_string()),
            url: None,
            points: Some(500),
            num_comments: Some(10),
        };
        assert_eq!(empty_id.convert_to_hn_item(), None);
    }
}
