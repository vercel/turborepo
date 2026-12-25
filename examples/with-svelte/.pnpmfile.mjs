// SvelteKit validates tsconfig files and generates route types with the
// TypeScript 6 JavaScript compiler API, which TypeScript 7 no longer ships.
// Give SvelteKit the official side-by-side TypeScript 6 package so the
// workspace itself can type-check with the latest TypeScript.
export const hooks = {
	readPackage(pkg) {
		if (pkg.name === '@sveltejs/kit') {
			delete pkg.peerDependencies?.typescript;
			delete pkg.peerDependenciesMeta?.typescript;
			pkg.dependencies = {
				...pkg.dependencies,
				typescript: 'npm:@typescript/typescript6@6.0.2'
			};
		}
		return pkg;
	}
};
