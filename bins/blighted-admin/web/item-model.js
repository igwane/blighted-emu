// SPDX-License-Identifier: AGPL-3.0-or-later
// An interactive viewer for a user-supplied, self-contained GLB. No external asset URLs.
import * as THREE from 'three';
import { OrbitControls } from '/web/OrbitControls.js';
import { GLTFLoader } from '/web/GLTFLoader.js';

function release(root) {
  const geometries = new Set();
  const materials = new Set();
  const textures = new Set();
  root.traverse(node => {
    if (node.geometry) geometries.add(node.geometry);
    for (const material of Array.isArray(node.material) ? node.material : [node.material]) {
      if (!material) continue;
      materials.add(material);
      for (const value of Object.values(material)) if (value?.isTexture) textures.add(value);
    }
  });
  for (const geometry of geometries) geometry.dispose();
  for (const texture of textures) {
    texture.dispose();
    texture.source?.data?.close?.();
  }
  for (const material of materials) material.dispose();
}

/** Makes one viewer. Dispose when switching items or preview modes. */
export function createModelViewer(canvas) {
  const renderer = new THREE.WebGLRenderer({ canvas, antialias: true, alpha: true });
  renderer.setPixelRatio(Math.min(window.devicePixelRatio || 1, 2));
  renderer.outputColorSpace = THREE.SRGBColorSpace;
  renderer.toneMapping = THREE.ACESFilmicToneMapping;
  renderer.setClearColor(0x000000, 0);
  const scene = new THREE.Scene();
  scene.add(new THREE.HemisphereLight(0xfff8e8, 0x879497, 2.2));
  const key = new THREE.DirectionalLight(0xfff5e5, 3.1);
  key.position.set(3, 5, 4);
  scene.add(key);
  const fill = new THREE.DirectionalLight(0xd8eaff, 1.4);
  fill.position.set(-4, 2, -2);
  scene.add(fill);
  const camera = new THREE.PerspectiveCamera(42, 1, 0.01, 100);
  const controls = new OrbitControls(camera, canvas);
  controls.enableDamping = true;
  controls.minDistance = 1.0;
  controls.maxDistance = 18;
  let object = null;
  let disposed = false;
  let frame = 0;
  function reset() {
    camera.position.set(3.2, 2.1, 3.8);
    controls.target.set(0, 0, 0);
    controls.update();
  }
  function resize() {
    if (disposed) return;
    const rect = canvas.getBoundingClientRect();
    const width = Math.max(1, Math.floor(rect.width));
    const height = Math.max(1, Math.floor(rect.height));
    renderer.setSize(width, height, false);
    camera.aspect = width / height;
    camera.updateProjectionMatrix();
  }
  const observer = new ResizeObserver(resize);
  observer.observe(canvas);
  function animate() {
    if (disposed) return;
    controls.update();
    renderer.render(scene, camera);
    frame = requestAnimationFrame(animate);
  }
  reset();
  resize();
  frame = requestAnimationFrame(animate);

  async function load(buffer) {
    if (!(buffer instanceof ArrayBuffer) || buffer.byteLength < 12 ||
        new DataView(buffer).getUint32(0, true) !== 0x46546c67) {
      throw new Error('Expected a binary glTF (.glb) file.');
    }
    const manager = new THREE.LoadingManager();
    manager.setURLModifier(url => {
      if (url.startsWith('blob:') || url.startsWith('data:')) return url;
      throw new Error('External model resources are not allowed; embed assets in the GLB.');
    });
    const loader = new GLTFLoader(manager);
    const gltf = await loader.parseAsync(buffer, '');
    const model = gltf.scene;
    if (disposed) {
      if (model) release(model);
      return;
    }
    if (!model) throw new Error('The model has no default scene.');
    const box = new THREE.Box3().setFromObject(model);
    const size = box.getSize(new THREE.Vector3());
    const centre = box.getCenter(new THREE.Vector3());
    const extent = Math.max(size.x, size.y, size.z);
    if (box.isEmpty() || !Number.isFinite(extent) || extent <= 0 ||
        ![centre.x, centre.y, centre.z].every(Number.isFinite)) {
      release(model);
      throw new Error('The model contains no previewable geometry.');
    }
    if (object) {
      scene.remove(object);
      release(object);
    }
    object = new THREE.Group();
    object.add(model);
    const scale = 2.6 / extent;
    object.scale.setScalar(scale);
    object.position.copy(centre).multiplyScalar(-scale);
    scene.add(object);
    reset();
    resize();
  }

  function dispose() {
    if (disposed) return;
    disposed = true;
    cancelAnimationFrame(frame);
    observer.disconnect();
    controls.dispose();
    if (object) release(object);
    renderer.dispose();
  }
  return { load, reset, dispose };
}
