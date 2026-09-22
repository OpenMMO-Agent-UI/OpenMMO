import type * as THREE from 'three'
import { viewRay, viewRayRun } from './view-direction'

const PARALLEL = 1e-6

/** True when [min, max] lies wholly on the side of `p` the ray leaves behind. */
function behind(d: number, min: number, max: number, p: number): boolean {
  return d > PARALLEL ? max <= p : d < -PARALLEL && min >= p
}

/**
 * Whether `box` stands between the player and the camera: the view ray from
 * the player runs through it for more than `minDepth`. `margin` widens the
 * box in XZ. Shared by the housing/tree/dungeon occluders so the camera
 * model lives in one place.
 */
export function isoCameraOccludesPlayer(
  box: THREE.Box3,
  px: number,
  py: number,
  pz: number,
  minDepth: number,
  margin = 0
): boolean {
  return (
    viewRayRun(
      box.min.x - margin,
      box.min.y,
      box.min.z - margin,
      box.max.x + margin,
      box.max.y,
      box.max.z + margin,
      px,
      py,
      pz
    ) > minDepth
  )
}

/**
 * `isoCameraOccludesPlayer` with about `margin` metres of screen slack, so walls
 * that clip the figure's edge count too. Boxes wholly behind the player on
 * either axis never count.
 */
export function isoCameraOccludesNearPlayer(
  box: THREE.Box3,
  px: number,
  py: number,
  pz: number,
  minDepth: number,
  margin: number
): boolean {
  if (behind(viewRay.x, box.min.x, box.max.x, px)) return false
  if (behind(viewRay.z, box.min.z, box.max.z, pz)) return false
  return isoCameraOccludesPlayer(
    box,
    px,
    py,
    pz,
    minDepth,
    margin * Math.SQRT1_2
  )
}
