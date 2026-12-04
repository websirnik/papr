import FeedAvatar from "./FeedAvatar";

interface Props {
  feedId: number;
  feedTitle: string;
  /** The feed's favicon, if the backend resolved one (letter avatar otherwise). */
  faviconUrl?: string | null;
  /** The title to show — the translated one when list translation is on. */
  title: string;
  /** The untranslated title, surfaced as a tooltip when `title` is a translation. */
  originalTitle?: string;
}

/**
 * The content of one row in the "Headlines" list layout: exactly two lines —
 * the feed (favicon + name), then the title on a single ellipsized line.
 * Nothing else: no time, snippet, thumbnail or status icons. Read / unread and
 * the selected row are carried by the surrounding `.art` row's weight and
 * colour (see `.art.headline` in styles.css), not by extra elements.
 */
export default function HeadlineRow({
  feedId,
  feedTitle,
  faviconUrl,
  title,
  originalTitle,
}: Props) {
  return (
    <>
      <div className="art-head">
        <FeedAvatar title={feedTitle} faviconUrl={faviconUrl} seed={feedId} />
        <span className="art-feed">{feedTitle}</span>
      </div>
      <h3 className="art-title" title={originalTitle}>
        {title}
      </h3>
    </>
  );
}
