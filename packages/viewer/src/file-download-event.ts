/**
 * The `filedownload` event: an app on the Seat asked to save a file to the
 * person's computer. The viewer saves it unless a listener calls
 * `preventDefault()`, to save it with `HotseatViewer.downloadFile` itself.
 */
export class SeatFileDownloadEvent extends Event {
  /** The file's path in the Seat's files directory. */
  readonly path: string;

  constructor(path: string) {
    super("filedownload", { cancelable: true });
    this.path = path;
  }
}
