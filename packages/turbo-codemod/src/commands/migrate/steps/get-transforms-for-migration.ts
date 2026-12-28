import { gt, lte, eq, major } from "semver";
import {
  TRANSFORMS,
  loadAllTransforms
} from "../../../utils/load-transformers";
import type { Transformer } from "../../../types";

export function getTransformsForMigration({
  fromVersion,
  toVersion
}: {
  fromVersion: string;
  toVersion: string;
}): Array<Transformer> {
  const fromMajor = fromVersion.split(".")[0];
  const isMajorBump = fromMajor !== toVersion.split(".")[0];
  const resolvedFromVersion = isMajorBump ? `${fromMajor}.0.0` : fromVersion;
  const candidates = major(fromVersion) < 2 ? loadAllTransforms() : TRANSFORMS;
  const transforms = candidates.filter((transformer) => {
    const inOriginalRange =
      gt(transformer.introducedIn, fromVersion) &&
      lte(transformer.introducedIn, toVersion);
    const idempotentAndInExpandedRange =
      (transformer.idempotent ?? true) &&
      gt(transformer.introducedIn, resolvedFromVersion) &&
      lte(transformer.introducedIn, toVersion);
    return inOriginalRange || idempotentAndInExpandedRange;
  });

  transforms.sort((a, b) => {
    if (gt(a.introducedIn, b.introducedIn)) {
      return 1;
    } else if (eq(a.introducedIn, b.introducedIn)) {
      return 0;
    }
    return -1;
  });

  return transforms;
}
