// File preparation has no dashboard or DOM state; failed sends keep their original chips.

export interface Attachment {
  file: Blob;
  name: string;
  mime: string;
  image: boolean;
}

interface UploadPlatform {
  pathForFile(file: Blob): Promise<string>;
  base64(file: Blob): Promise<string>;
}

type SaveAttachment = (params: { name: string; data: string; mime: string }) => Promise<{ path: string }>;

/** Convert one send's captured files to server paths without consuming dashboard state. */
export async function prepareAttachments(
  pending: readonly Attachment[],
  platform: UploadPlatform,
  save: SaveAttachment,
): Promise<{ images: string[]; files: string[] }> {
  const images: string[] = [];
  const files: string[] = [];
  for (const entry of pending) {
    let path = await platform.pathForFile(entry.file);
    if (!path) {
      const saved = await save({ name: entry.name, data: await platform.base64(entry.file), mime: entry.mime });
      path = saved.path;
    }
    (entry.image ? images : files).push(path);
  }
  return { images, files };
}
