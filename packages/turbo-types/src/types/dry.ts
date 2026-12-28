export interface DryRun {
  id: string;
  version: string;
  turboVersion: string;
  monorepo: boolean;
  packages?: Array<string>;
  frameworkInference: boolean;
}
